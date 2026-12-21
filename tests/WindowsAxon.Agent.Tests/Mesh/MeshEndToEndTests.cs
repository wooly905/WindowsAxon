using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using DocumentFormat.OpenXml;
using DocumentFormat.OpenXml.Packaging;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using NSubstitute;
using WindowsAxon.Agent.Selection;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tests.Fakes;
using WindowsAxon.App;
using WindowsAxon.Hub;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;
using WindowsAxon.Mesh.PeerToPeer;
using W = DocumentFormat.OpenXml.Wordprocessing;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class MeshEndToEndTests
{
    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task Remote_agent_reads_large_document_through_mesh(bool central)
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-remote-document-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "large.docx");
        var bytes = new byte[5_500_000];
        new Random(713).NextBytes(bytes);
        using (var document = WordprocessingDocument.Create(path, WordprocessingDocumentType.Document))
        {
            var part = document.AddMainDocumentPart();
            part.Document = new W.Document(new W.Body(
                new W.Paragraph(new W.Run(new W.Text("remote document target phrase"))),
                new W.Paragraph(new W.Run(new W.Text(Convert.ToBase64String(bytes))))));
        }
        Assert.True(new FileInfo(path).Length > 5 * 1024 * 1024);

        var model = new ScriptedChatClient()
            .Reply(JsonSerializer.Serialize(new { thought = "enable files", action = "enable_tools", args = new { group = "files" } }))
            .Reply(JsonSerializer.Serialize(new { thought = "outline", action = "fs_read_document_outline", args = new { path } }))
            .Reply(JsonSerializer.Serialize(new { thought = "search", action = "fs_search_document", args = new { path, query = "remote document target phrase" } }))
            .Reply(JsonSerializer.Serialize(new { thought = "read", action = "fs_read_document", args = new { path, section = 1 } }))
            .Reply(JsonSerializer.Serialize(new { thought = "done", action = "final_answer", answer = "remote document target phrase" }));
        using var service = new DesktopChatService(Substitute.For<IApprovalPrompter>(),
            Substitute.For<IStepLimitPrompter>(), settingsPath: Path.Combine(folder, "settings.json"),
            chatHistoryFolder: Path.Combine(folder, "history"));
        var settings = service.Settings;
        var endpoint = new EndpointSettings { BaseUrl = new UriBuilder(Uri.UriSchemeHttps, "example.invalid").Uri.ToString() };
        var chat = settings.Chat with { ToolSelection = ToolSelectionMode.Groups, McpServers = [], Mesh = new MeshSettings(), ApprovalLevel = ApprovalLevel.Read };
        typeof(DesktopChatService).GetProperty(nameof(DesktopChatService.Settings))!.SetValue(service,
            settings with { Chat = chat, Endpoints = new Dictionary<string, EndpointSettings> { [chat.Endpoint] = endpoint } });
        service.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

        await using var hub = central ? await TestHubServer.StartAsync(token: null) : null;
        IMeshNode sender;
        IMeshNode receiver;
        if (hub is not null)
        {
            sender = new HubMeshNode(hub.WebSocketUri, "Sender", null, (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
            receiver = new HubMeshNode(hub.WebSocketUri, "Receiver", null, service.HandleIncomingRemoteTaskAsync);
        }
        else
        {
            using var udp = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
            var port = ((IPEndPoint)udp.Client.LocalEndPoint!).Port;
            udp.Close();
            var options = new PeerMeshOptions { DiscoveryPort = port, LoopbackOnly = true, BeaconInterval = TimeSpan.FromMilliseconds(200) };
            var pair = Guid.NewGuid().ToString("N");
            sender = new PeerMeshNode("Sender", pair, (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)), options);
            receiver = new PeerMeshNode("Receiver", pair, service.HandleIncomingRemoteTaskAsync, options);
        }

        await using (sender)
        await using (receiver)
        {
            sender.Start();
            receiver.Start();
            await WaitUntilAsync(() => sender.OnlinePeers.Contains("Receiver"));
            var approvals = new List<string>();
            var tools = new List<string>();
            var result = await sender.RunRemoteTaskAsync("Receiver", "Read the synthetic document.", "document-test", false,
                tools.Add, (request, _) => { approvals.Add(request.ToolName); return Task.FromResult(RemoteApprovalAnswer.Allow); },
                TestContext.Current.CancellationToken);
            Assert.True(result.Status == RemoteRunStatus.Answered, $"{result.Text}; model calls: {model.Calls.Count}; tools: {string.Join(", ", tools)}");
            Assert.Contains("remote document target phrase", result.Text);
            Assert.Contains("fs_read_document_outline", tools);
            Assert.Contains("fs_search_document", tools);
            Assert.Contains("fs_read_document", tools);
            Assert.Equal(3, approvals.Count);
            var observations = string.Join("\n", model.Calls.SelectMany(call => call.Messages).Select(message => message.Text));
            Assert.Contains("remote document target phrase", observations);
            Assert.Contains("Section 1:", observations);
        }
    }

    [Fact]
    public async Task DispatchesTaskStreamsToolAndForwardsApprovalToCaller()
    {
        await using var hub = await TestHubServer.StartAsync(token: "secret-token");
        var toolsObserved = new List<string>();
        TaskApprovalRequestPayload? observedApproval = null;

        await using var clientA = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer A",
                                                 "secret-token",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "unused", 0)));

        await using var clientB = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer B",
                                                 "secret-token",
                                                 async (task, ct) =>
                                                 {
                                                     task.ReportToolStarted("disk_get_usage");
                                                     var answer = await task.RequestApprovalAsync(
                                                         new TaskApprovalRequestPayload(task.TaskId,
                                                                                        Guid.NewGuid().ToString("N"),
                                                                                        "fs_delete",
                                                                                        "{\"path\":\"C:\\\\temp\\\\old.log\"}",
                                                                                        "Delete file?",
                                                                                        false),
                                                         ct);
                                                     return new RemoteTaskResult(RemoteRunStatus.Answered,
                                                                                 $"Free space: 120 GB (approval={answer}, prompt={task.Prompt})",
                                                                                 2);
                                                 });

        clientA.Start();
        clientB.Start();

        await WaitUntilAsync(() => clientA.OnlinePeers.Contains("Computer B") && clientB.OnlinePeers.Contains("Computer A"));

        var ct = TestContext.Current.CancellationToken;
        var result = await clientA.RunRemoteTaskAsync("Computer B",
                                                      "show me your harddrive free space",
                                                      "conv-1",
                                                      false,
                                                      tool => toolsObserved.Add(tool),
                                                      (req, _) =>
                                                      {
                                                          observedApproval = req;
                                                          return Task.FromResult(RemoteApprovalAnswer.Allow);
                                                      },
                                                      ct);

        Assert.Equal(RemoteRunStatus.Answered, result.Status);
        Assert.Contains("Free space: 120 GB", result.Text);
        Assert.Contains("approval=Allow", result.Text);
        Assert.Contains("disk_get_usage", toolsObserved);
        Assert.NotNull(observedApproval);
        Assert.Equal("fs_delete", observedApproval.ToolName);
    }

    [Fact]
    public async Task TaskEndClosesTheCallersOpenApprovalPrompt()
    {
        var promptOpened = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var promptClosed = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        await using var hub = await TestHubServer.StartAsync(token: null);
        await using var nodeA = new HubMeshNode(hub.WebSocketUri,
                                                "Computer A",
                                                null,
                                                (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "unused", 0)));
        await using var nodeB = new HubMeshNode(hub.WebSocketUri,
                                                "Computer B",
                                                null,
                                                async (task, ct) =>
                                                 {
                                                     // Asks the caller, then stops before the answer, as when the user on B presses Stop.
                                                     _ = task.RequestApprovalAsync(new TaskApprovalRequestPayload(task.TaskId,
                                                                                                                  Guid.NewGuid().ToString("N"),
                                                                                                                  "script_run",
                                                                                                                  "{}",
                                                                                                                  "Run the script?",
                                                                                                                  false),
                                                                                   ct);
                                                     await promptOpened.Task.WaitAsync(ct);
                                                     return new RemoteTaskResult(RemoteRunStatus.Cancelled, "The user on Computer B stopped this request.", 1);
                                                 });
        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B") && nodeB.OnlinePeers.Contains("Computer A"));
        var ct = TestContext.Current.CancellationToken;
        var result = await nodeA.RunRemoteTaskAsync("Computer B",
                                                    "run the script",
                                                    "conv-stop",
                                                    false,
                                                    _ => { },
                                                    async (_, token) =>
                                                    {
                                                        promptOpened.TrySetResult();
                                                        try
                                                        {
                                                            await Task.Delay(Timeout.Infinite, token);
                                                        }
                                                        catch (OperationCanceledException)
                                                        {
                                                            promptClosed.TrySetResult();
                                                            throw;
                                                        }

                                                        return RemoteApprovalAnswer.Allow;
                                                    },
                                                    ct);

        Assert.Equal(RemoteRunStatus.Cancelled, result.Status);
        await promptClosed.Task.WaitAsync(TimeSpan.FromSeconds(5), ct);
    }

    [Fact]
    public async Task HubRpcCancellationIsHonoredWhenItFollowsTheRequestImmediately()
    {
        const int requestCount = 32;
        const string approvalTopic = "agent.approval";
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(TestContext.Current.CancellationToken);
        deadline.CancelAfter(TimeSpan.FromSeconds(10));
        var received = new TaskCompletionSource<RpcResponsePayload[]>(TaskCreationOptions.RunContinuationsAsynchronously);
        await using var hub = await TestHubServer.StartAsync(null, async (socket, connectionToken) =>
        {
            using var linked = CancellationTokenSource.CreateLinkedTokenSource(deadline.Token, connectionToken);
            var token = linked.Token;
            using var channel = new WebSocketJsonChannel(socket);
            try
            {
                Assert.Equal(MeshMessageTypes.Register, (await channel.ReceiveAsync(token))?.Type);
                await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.Registered,
                                                            new RegisteredPayload("Caller", ["Worker"])), token);
                for (var index = 0; index < requestCount; index++)
                {
                    var id = $"approval-{index}";
                    var request = new RpcRequestPayload(id, "Worker", "Caller", approvalTopic,
                                                       MeshEnvelope.EmptyObject, id, 0);
                    await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.RpcRequest, request), token);
                    await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.RpcCancel,
                                                                new RpcCancelPayload(id)), token);
                }

                var responses = new RpcResponsePayload[requestCount];
                for (var index = 0; index < responses.Length; index++)
                {
                    responses[index] = Assert.IsType<RpcResponsePayload>(
                        (await channel.ReceiveAsync(token))?.DeserializePayload<RpcResponsePayload>());
                }

                received.TrySetResult(responses);
            }
            catch (Exception ex)
            {
                received.TrySetException(ex);
            }
        });
        await using var caller = new HubMeshNode(hub.WebSocketUri, "Caller", null,
            (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "unused", 0)));
        caller.RegisterRpcHandler(approvalTopic, async (_, token) =>
        {
            await Task.Delay(Timeout.Infinite, token);
            return RpcResult.Ok(MeshEnvelope.EmptyObject);
        });
        caller.Start();

        var responses = await received.Task.WaitAsync(deadline.Token);
        Assert.All(responses, response =>
        {
            Assert.False(response.Success);
            Assert.Equal("Cancelled.", response.Error);
        });
        Assert.Equal(requestCount, responses.Select(response => response.CorrelationId).Distinct().Count());
    }

    [Fact]
    public async Task CancellingOnCallerCancelsExecutionOnTarget()
    {
        await using var hub = await TestHubServer.StartAsync(token: null);
        var targetStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var targetCancelled = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

        await using var clientA = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer A",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));

        await using var clientB = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer B",
                                                 null,
                                                 async (_, ct) =>
                                                 {
                                                     targetStarted.TrySetResult();
                                                     try
                                                     {
                                                         await Task.Delay(TimeSpan.FromSeconds(30), ct);
                                                         return new RemoteTaskResult(RemoteRunStatus.Answered, "done", 1);
                                                     }
                                                     catch (OperationCanceledException)
                                                     {
                                                         targetCancelled.TrySetResult();
                                                         throw;
                                                     }
                                                 });

        clientA.Start();
        clientB.Start();
        await WaitUntilAsync(() => clientA.OnlinePeers.Contains("Computer B"));

        using var cts = new CancellationTokenSource();
        var runTask = clientA.RunRemoteTaskAsync("Computer B",
                                                 "long task",
                                                 "conv-cancel",
                                                 false,
                                                 _ => { },
                                                 (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                                 cts.Token);

        var testCt = TestContext.Current.CancellationToken;
        await targetStarted.Task.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        cts.Cancel();

        var result = await runTask.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        await targetCancelled.Task.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        Assert.Equal(RemoteRunStatus.Cancelled, result.Status);
    }

    [Fact]
    public async Task RejectsDuplicateNodeName()
    {
        await using var hub = await TestHubServer.StartAsync(token: null);

        await using var first = new HubMeshNode(hub.WebSocketUri,
                                               "Computer A",
                                               null,
                                               (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
        first.Start();
        await WaitUntilAsync(() => first.State == MeshConnectionState.Connected);

        await using var duplicate = new HubMeshNode(hub.WebSocketUri,
                                                   "Computer A",
                                                   null,
                                                   (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
        duplicate.Start();
        await WaitUntilAsync(() => duplicate.State == MeshConnectionState.Error);

        Assert.Contains("already connected", duplicate.StatusMessage, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public async Task FailsPromptlyWhenTargetDisconnectsMidTask()
    {
        await using var hub = await TestHubServer.StartAsync(token: null);
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

        await using var clientA = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer A",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));

        var clientB = new HubMeshNode(hub.WebSocketUri,
                                     "Computer B",
                                     null,
                                     async (_, ct) =>
                                     {
                                         started.TrySetResult();
                                         await Task.Delay(TimeSpan.FromSeconds(30), ct);
                                         return new RemoteTaskResult(RemoteRunStatus.Answered, "", 0);
                                     });

        clientA.Start();
        clientB.Start();
        await WaitUntilAsync(() => clientA.OnlinePeers.Contains("Computer B"));

        var testCt = TestContext.Current.CancellationToken;
        var runTask = clientA.RunRemoteTaskAsync("Computer B",
                                                 "work",
                                                 "conv-disconnect",
                                                 false,
                                                 _ => { },
                                                 (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                                 testCt);

        await started.Task.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        await clientB.DisposeAsync();

        var result = await runTask.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        Assert.Equal(RemoteRunStatus.Failed, result.Status);
        Assert.Contains("disconnected", result.Text, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public async Task ForwardsConversationIdAndForceNewRequestAcrossHub()
    {
        await using var hub = await TestHubServer.StartAsync(token: null);
        var received = new List<(string ConversationId, bool ForceNewRequest, string Prompt)>();

        await using var clientA = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer A",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));

        await using var clientB = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer B",
                                                 null,
                                                 (task, _) =>
                                                 {
                                                     received.Add((task.ConversationId, task.ForceNewRequest, task.Prompt));
                                                     return Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "ok", 1));
                                                 });

        clientA.Start();
        clientB.Start();
        await WaitUntilAsync(() => clientA.OnlinePeers.Contains("Computer B"));

        var ct = TestContext.Current.CancellationToken;
        await clientA.RunRemoteTaskAsync("Computer B",
                                         "remove duck.pdf",
                                         "conv-shared",
                                         false,
                                         _ => { },
                                         (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                         ct);
        await clientA.RunRemoteTaskAsync("Computer B",
                                         "it is d:\\temp folder",
                                         "conv-shared",
                                         true,
                                         _ => { },
                                         (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                         ct);

        Assert.Equal(2, received.Count);
        Assert.Equal(("conv-shared", false, "remove duck.pdf"), received[0]);
        Assert.Equal(("conv-shared", true, "it is d:\\temp folder"), received[1]);
    }

    private static async Task WaitUntilAsync(Func<bool> condition, int timeoutMs = 5000)
    {
        var deadline = DateTime.UtcNow.AddMilliseconds(timeoutMs);
        while (!condition())
        {
            if (DateTime.UtcNow > deadline)
            {
                throw new TimeoutException("Condition was not met within the timeout.");
            }

            await Task.Delay(25);
        }
    }

    private sealed class TestHubServer(WebApplication app, Uri webSocketUri) : IAsyncDisposable
    {
        public Uri WebSocketUri { get; } = webSocketUri;

        public static async Task<TestHubServer> StartAsync(
            string? token,
            Func<WebSocket, CancellationToken, Task>? handleConnection = null)
        {
            var builder = WebApplication.CreateBuilder();
            builder.Logging.ClearProviders();
            builder.WebHost.ConfigureKestrel(options => options.Listen(IPAddress.Loopback, 0));
            builder.Services.AddSingleton<MeshHubRouter>();
            var app = builder.Build();
            app.UseWebSockets();
            app.Map("/ws", async (HttpContext context, MeshHubRouter router) =>
            {
                if (!context.WebSockets.IsWebSocketRequest)
                {
                    context.Response.StatusCode = StatusCodes.Status400BadRequest;
                    return;
                }

                if (!string.IsNullOrWhiteSpace(token))
                {
                    var header = context.Request.Headers.Authorization.ToString();
                    if (!header.StartsWith("Bearer ", StringComparison.OrdinalIgnoreCase)
                        || !CryptographicOperations.FixedTimeEquals(
                            Encoding.UTF8.GetBytes(header["Bearer ".Length..].Trim()),
                            Encoding.UTF8.GetBytes(token)))
                    {
                        context.Response.StatusCode = StatusCodes.Status401Unauthorized;
                        return;
                    }
                }

                using var socket = await context.WebSockets.AcceptWebSocketAsync();
                await (handleConnection ?? router.HandleConnectionAsync)(socket, context.RequestAborted);
            });

            await app.StartAsync();
            var addresses = app.Services.GetRequiredService<IServer>().Features.Get<IServerAddressesFeature>()!;
            var httpUri = new Uri(addresses.Addresses.First());
            var wsUri = new Uri($"ws://127.0.0.1:{httpUri.Port}/ws");
            return new TestHubServer(app, wsUri);
        }

        public async ValueTask DisposeAsync()
        {
            await app.StopAsync();
            await app.DisposeAsync();
        }
    }
}

