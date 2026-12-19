using System.Net;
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

public sealed class HubFileStoreTests : IDisposable
{
    private const string HubToken = "secret-hub-token";
    private readonly string _root = Path.Combine(Path.GetTempPath(), $"axon-files-{Guid.NewGuid():N}");

    public void Dispose()
    {
        if (Directory.Exists(_root))
        {
            Directory.Delete(_root, recursive: true);
        }
    }

    [Fact]
    public async Task NodesUploadLargeAndSameNameFilesAndDownloadThemWithResume()
    {
        var ct = TestContext.Current.CancellationToken;
        var store = new HubFileStore(Path.Combine(_root, "hub"));
        await using var app = await StartHubAsync(HubToken, store, ct);
        var hubUrl = HubUrl(app);
        using var http = new HttpClient();
        var uploader = new HubFileClient(http, hubUrl, HubToken, "Workstation-01");
        var downloader = new HubFileClient(http, hubUrl, HubToken, "Workstation-02");

        // Larger than the Kestrel default request body limit of 30 MB.
        var large = WriteRandomFile(Path.Combine(_root, "a", "report.bin"), 31 * 1024 * 1024);
        var small = WriteRandomFile(Path.Combine(_root, "b", "report.bin"), 1000);

        var first = await uploader.UploadAsync(large, cancellationToken: ct);
        var second = await uploader.UploadAsync(small, cancellationToken: ct);

        Assert.NotEqual(first.Id, second.Id);
        Assert.Equal("report.bin", first.FileName);
        Assert.Equal("report.bin", second.FileName);
        Assert.Equal("Workstation-01", first.UploadedBy);
        Assert.Empty(Directory.EnumerateFileSystemEntries(Path.Combine(store.Root, ".staging")));

        var listed = await downloader.ListAsync(ct);
        Assert.Equal([second.Id, first.Id], listed.Select(f => f.Id));

        // An interrupted download left the first 1 MB; the next call resumes it.
        var target = Path.Combine(_root, "downloads");
        Directory.CreateDirectory(target);
        await File.WriteAllBytesAsync(Path.Combine(target, $".hub-{first.Id}.part"),
                                      (await File.ReadAllBytesAsync(large, ct))[..(1024 * 1024)],
                                      ct);

        var gotFirst = await downloader.DownloadAsync(first.Id, target, cancellationToken: ct);
        var gotSecond = await downloader.DownloadAsync(second.Id, target, cancellationToken: ct);

        Assert.Equal(Path.Combine(target, "report.bin"), gotFirst.SavedPath);
        Assert.Equal(Path.Combine(target, "report (1).bin"), gotSecond.SavedPath);
        Assert.Equal(await File.ReadAllBytesAsync(large, ct), await File.ReadAllBytesAsync(gotFirst.SavedPath, ct));
        Assert.Equal(await File.ReadAllBytesAsync(small, ct), await File.ReadAllBytesAsync(gotSecond.SavedPath, ct));
        Assert.Equal(2, Directory.GetFiles(target).Length);

        // A new Hub process reads the same files from disk.
        Assert.Equal([second.Id, first.Id], new HubFileStore(store.Root).List().Select(f => f.Id));
    }

    [Fact]
    public async Task NodeDeletesAFileForEveryNodeButNotWhileItIsInUse()
    {
        var ct = TestContext.Current.CancellationToken;
        var store = new HubFileStore(Path.Combine(_root, "hub"));
        await using var app = await StartHubAsync(HubToken, store, ct);
        using var http = new HttpClient();
        var client = new HubFileClient(http, HubUrl(app), HubToken, "Workstation-01");
        var kept = await client.UploadAsync(WriteRandomFile(Path.Combine(_root, "a", "kept.bin"), 1000),
                                            cancellationToken: ct);
        var removed = await client.UploadAsync(WriteRandomFile(Path.Combine(_root, "b", "removed.bin"), 1000),
                                               cancellationToken: ct);

        // A download holds the data file open, so the Hub keeps the file.
        Assert.True(store.TryGet(removed.Id, out _, out var dataPath));
        await using (new FileStream(dataPath, FileMode.Open, FileAccess.Read, FileShare.Read))
        {
            var inUse = await Assert.ThrowsAsync<HttpRequestException>(() => client.DeleteAsync(removed.Id, ct));
            Assert.Equal(HttpStatusCode.Conflict, inUse.StatusCode);
            Assert.Equal("The Hub file store returned 409 Conflict: "
                         + $"'removed.bin' (id {removed.Id}) is being downloaded by a node, so the Hub did not delete it. "
                         + "Try again after the download ends.",
                         inUse.Message);
        }

        Assert.Equal([removed.Id, kept.Id], (await client.ListAsync(ct)).Select(f => f.Id));

        var deleted = await client.DeleteAsync(removed.Id.ToUpperInvariant(), ct);

        Assert.Equal(removed.Id, deleted.Id);
        Assert.Equal([kept.Id], (await client.ListAsync(ct)).Select(f => f.Id));
        Assert.False(Directory.Exists(Path.Combine(store.Root, removed.Id)));

        var missing = await Assert.ThrowsAsync<HttpRequestException>(() => client.DeleteAsync(removed.Id, ct));
        Assert.Equal(HttpStatusCode.NotFound, missing.StatusCode);
    }

    [Fact]
    public async Task FileStoreNeedsTheHubTokenAndIsOffWithoutOne()
    {
        var ct = TestContext.Current.CancellationToken;
        using var http = new HttpClient();

        await using (var app = await StartHubAsync(HubToken, new HubFileStore(Path.Combine(_root, "hub")), ct))
        {
            var wrongToken = new HubFileClient(http, HubUrl(app), "wrong", "Workstation-01");
            var error = await Assert.ThrowsAsync<HttpRequestException>(() => wrongToken.ListAsync(ct));
            Assert.Equal(HttpStatusCode.Unauthorized, error.StatusCode);
        }

        await using (var app = await StartHubAsync(null, new HubFileStore(Path.Combine(_root, "hub")), ct))
        {
            var noToken = new HubFileClient(http, HubUrl(app), null, "Workstation-01");
            var error = await Assert.ThrowsAsync<HttpRequestException>(() => noToken.ListAsync(ct));
            Assert.Equal(HttpStatusCode.NotFound, error.StatusCode);
        }
    }

    private static string WriteRandomFile(string path, int length)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        var bytes = new byte[length];
        Random.Shared.NextBytes(bytes);
        File.WriteAllBytes(path, bytes);

        return path;
    }

    private static Uri HubUrl(WebApplication app)
    {
        var address = new Uri(app.Services.GetRequiredService<IServer>()
                                 .Features.Get<IServerAddressesFeature>()!
                                 .Addresses
                                 .First());

        return new Uri($"ws://127.0.0.1:{address.Port}/ws");
    }

    private static async Task<WebApplication> StartHubAsync(string? token, HubFileStore store, CancellationToken ct)
    {
        var builder = WebApplication.CreateBuilder();
        builder.Logging.ClearProviders();
        builder.WebHost.ConfigureKestrel(options => options.Listen(IPAddress.Loopback, 0));
        builder.Services.AddSingleton(store);
        builder.Services.AddSingleton<MeshHubRouter>();
        builder.Services.AddSingleton<HubUpdateService>();
        var app = builder.Build();
        HubEndpoints.Map(app, token, () => null);
        await app.StartAsync(ct);

        return app;
    }
}
