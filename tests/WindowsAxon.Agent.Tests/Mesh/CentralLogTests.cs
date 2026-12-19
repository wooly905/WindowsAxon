using System.Net;
using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Text.Json;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using WindowsAxon.Hub;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class CentralLogTests : IDisposable
{
    private const string HubToken = "secret-hub-token";
    private readonly string _root = Path.Combine(Path.GetTempPath(), $"axon-logs-{Guid.NewGuid():N}");

    public void Dispose()
    {
        if (Directory.Exists(_root))
        {
            Directory.Delete(_root, recursive: true);
        }
    }

    [Fact]
    public async Task NodeUploadsSpooledRecordsAndHubServesThemOnlyWithToken()
    {
        var ct = TestContext.Current.CancellationToken;
        var store = new HubLogStore(Path.Combine(_root, "hub"));
        int? uiPort = null;
        await using var app = await StartHubAsync(store, () => uiPort, ct);
        var addresses = app.Services.GetRequiredService<IServer>()
                           .Features.Get<IServerAddressesFeature>()!
                           .Addresses
                           .Select(a => new Uri(a))
                           .ToList();
        var hubUri = addresses[0];
        var uiUri = addresses[1];
        uiPort = uiUri.Port;

        // Records written before the node connects stay in the spool and go up after registration.
        using var forwarder = new HubLogForwarder(Path.Combine(_root, "node"));
        forwarder.Enqueue(HubLogKinds.Audit,
                          HubLogLevels.Info,
                          new { tool = "disk_get_usage", decision = "allow" });
        forwarder.Enqueue(HubLogKinds.Chat,
                          HubLogLevels.Info,
                          new { direction = "local", prompt = "free space?" });
        forwarder.Enqueue(HubLogKinds.Warning,
                          HubLogLevels.Warning,
                          new { source = "app", message = "MCP server 'x' did not connect" });

        await using var client = new HubMeshNode(new Uri($"ws://127.0.0.1:{hubUri.Port}/ws"),
                                                "Workstation-01",
                                                HubToken,
                                                (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered,
                                                                                               "",
                                                                                               0)),
                                                hubLogs: forwarder);
        client.Start();
        await WaitUntilAsync(() => forwarder.PendingCount == 0, ct);

        // A record written while connected is uploaded without a reconnect.
        forwarder.Enqueue(HubLogKinds.Audit,
                          HubLogLevels.Error,
                          new { tool = "fs_delete", error = "Access denied" });
        await WaitUntilAsync(() => forwarder.PendingCount == 0, ct);

        using var http = new HttpClient();
        var anonymous = await http.GetAsync(new Uri(uiUri, "/api/logs"), ct);
        Assert.Equal(HttpStatusCode.Unauthorized, anonymous.StatusCode);

        http.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", HubToken);
        var all = await http.GetFromJsonAsync<JsonElement>(new Uri(uiUri, "/api/logs"), ct);
        Assert.Equal(["Workstation-01"], all.GetProperty("nodes").EnumerateArray().Select(n => n.GetString()));
        var records = all.GetProperty("records").EnumerateArray().ToList();
        Assert.Equal(4, records.Count);
        Assert.All(records, r => Assert.Equal("Workstation-01", r.GetProperty("node").GetString()));
        Assert.Equal([4L, 3L, 2L, 1L], records.Select(r => r.GetProperty("seq").GetInt64()));

        var errorsUri = new Uri(uiUri, "/api/logs?kind=audit&level=error&q=denied");
        var errors = await http.GetFromJsonAsync<JsonElement>(errorsUri, ct);
        var error = Assert.Single(errors.GetProperty("records").EnumerateArray());
        Assert.Equal("fs_delete", error.GetProperty("data").GetProperty("tool").GetString());
    }

    [Fact]
    public void SpoolSurvivesRestartAndKeepsOnlyUnacknowledgedRecords()
    {
        var folder = Path.Combine(_root, "node");
        string streamId;

        using (var first = new HubLogForwarder(folder))
        {
            first.Enqueue(HubLogKinds.Chat, HubLogLevels.Info, new { prompt = "one" });
            first.Enqueue(HubLogKinds.Chat, HubLogLevels.Info, new { prompt = "two" });
            first.Enqueue(HubLogKinds.Chat, HubLogLevels.Info, new { prompt = "three" });
            streamId = TakeBatch(first).StreamId;
            first.Acknowledge(streamId, 1);
        }

        using var restarted = new HubLogForwarder(folder);
        restarted.Enqueue(HubLogKinds.Chat, HubLogLevels.Info, new { prompt = "four" });
        var batch = TakeBatch(restarted);

        Assert.Equal(streamId, batch.StreamId);
        Assert.Equal([2L, 3L, 4L], batch.Records.Select(r => r.Seq));
    }

    [Fact]
    public void HubStoresARecordOnceWhenANodeSendsItAgain()
    {
        var store = new HubLogStore(Path.Combine(_root, "hub"));

        Assert.Equal(2, store.Append("Node-A", Batch("s1", 1, 2)).LastSeq);
        // The ack was lost, so the node sends records 1-2 again with record 3.
        Assert.Equal(3, store.Append("Node-A", Batch("s1", 1, 2, 3)).LastSeq);
        // A reset spool uses a new stream id, and its sequence starts again.
        Assert.Equal(1, store.Append("Node-A", Batch("s2", 1)).LastSeq);

        // An interrupted write can leave a line in the file twice.
        var dayFile = Directory.GetFiles(Path.Combine(store.Root, "Node-A"), "*.jsonl").Single();
        File.AppendAllText(dayFile, File.ReadLines(dayFile).First() + "\n");

        var stored = store.Query(new HubLogQuery(Node: "Node-A"));
        Assert.Equal(4, stored.Count);
        Assert.Equal(3, stored.Count(r => r.StreamId == "s1"));
    }

    [Fact]
    public void HubFindsChineseTextAndKeepsItReadableOnDisk()
    {
        var store = new HubLogStore(Path.Combine(_root, "hub"));
        var data = JsonSerializer.SerializeToElement(new { prompt = "查詢磁碟空間 <C:>", response = "剩 120 GB" },
                                                     HubLogJson.Options);
        var record = new HubLogRecord(1, DateTimeOffset.UtcNow, HubLogKinds.Chat, HubLogLevels.Info, data);
        store.Append("Node-A", new LogBatchPayload("s1", [record]));

        Assert.Single(store.Query(new HubLogQuery(Text: "磁碟")));
        Assert.Single(store.Query(new HubLogQuery(Text: "<C:>")));
        Assert.Empty(store.Query(new HubLogQuery(Text: "印表機")));

        var dayFile = Directory.GetFiles(Path.Combine(store.Root, "Node-A"), "*.jsonl").Single();
        Assert.Contains("查詢磁碟空間", File.ReadAllText(dayFile), StringComparison.Ordinal);
    }

    [Fact]
    public void NodeNamesThatSanitizeToTheSameFolderStaySeparate()
    {
        var store = new HubLogStore(Path.Combine(_root, "hub"));

        store.Append("a:b", Batch("s1", 1));
        store.Append("a_b", Batch("s2", 1, 2));

        Assert.Single(store.Query(new HubLogQuery(Node: "a:b")));
        Assert.Equal(2, store.Query(new HubLogQuery(Node: "a_b")).Count);
        Assert.Equal(["a:b", "a_b"], store.Nodes());
    }

    private static LogBatchPayload Batch(string streamId, params long[] seqs)
    {
        var data = JsonSerializer.SerializeToElement(new { message = "x" });

        return new LogBatchPayload(streamId,
                                   [.. seqs.Select(seq => new HubLogRecord(seq,
                                                                           DateTimeOffset.UtcNow,
                                                                           HubLogKinds.Warning,
                                                                           HubLogLevels.Warning,
                                                                           data))]);
    }

    private static LogBatchPayload TakeBatch(HubLogForwarder forwarder)
    {
        LogBatchPayload? captured = null;
        using var cts = new CancellationTokenSource();
        var run = forwarder.RunAsync((batch, _) =>
                                     {
                                         captured = batch;
                                         cts.Cancel();

                                         return Task.CompletedTask;
                                     },
                                     cts.Token);

        Assert.ThrowsAny<OperationCanceledException>(() => run.GetAwaiter().GetResult());

        return captured!;
    }

    private static async Task<WebApplication> StartHubAsync(HubLogStore store,
                                                            Func<int?> getUiPort,
                                                            CancellationToken ct)
    {
        var builder = WebApplication.CreateBuilder();
        builder.Logging.ClearProviders();
        builder.WebHost.ConfigureKestrel(options =>
        {
            options.Listen(IPAddress.Loopback, 0);
            options.Listen(IPAddress.Loopback, 0);
        });
        builder.Services.AddSingleton(store);
        builder.Services.AddSingleton<MeshHubRouter>();
        builder.Services.AddSingleton<HubUpdateService>();
        var app = builder.Build();
        HubEndpoints.Map(app, HubToken, getUiPort);
        await app.StartAsync(ct);

        return app;
    }

    private static async Task WaitUntilAsync(Func<bool> condition, CancellationToken ct)
    {
        var deadline = DateTime.UtcNow.AddSeconds(10);

        while (!condition())
        {
            if (DateTime.UtcNow > deadline)
            {
                throw new TimeoutException("Condition was not met in time.");
            }

            await Task.Delay(25, ct);
        }
    }
}
