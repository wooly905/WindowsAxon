using System.Text.Json;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.Extensions.DependencyInjection;
using ModelContextProtocol.Server;
using NSubstitute;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Selection;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tests.Fakes;
using WindowsAxon.App;
using WindowsAxon.Mesh;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class RemoteConversationSessionTests
{
    private static CancellationToken Ct => TestContext.Current.CancellationToken;

    private static string Final(string answer, string action = "final_answer") =>
        JsonSerializer.Serialize(new { thought = "t", action, answer });

    private static DesktopChatService CreateService(out string tempDir)
    {
        tempDir = Path.Combine(Path.GetTempPath(), $"WindowsAxon-RemoteSession-{Guid.NewGuid():N}");
        Directory.CreateDirectory(tempDir);
        var approvals = Substitute.For<IApprovalPrompter>();
        var stepLimits = Substitute.For<IStepLimitPrompter>();
        var service = new DesktopChatService(approvals,
                                             stepLimits,
                                             settingsPath: Path.Combine(tempDir, "settings.json"),
                                             chatHistoryFolder: Path.Combine(tempDir, "history"));
        // Remote sessions connect to every enabled MCP server; keep tests off the network.
        foreach (var server in service.Settings.Chat.McpServers.ToList())
        {
            service.DeleteMcpServer(server.Name);
        }

        return service;
    }

    [Fact]
    public async Task RemoteSessionCannotReadLocalTerminalBuffer()
    {
        using var service = CreateService(out var tempDir);
        try
        {
            service.TerminalBuffer.AppendStatus("LOCAL_SECRET_ENV=top-secret-123");
            var model = new ScriptedChatClient()
                .Reply(JsonSerializer.Serialize(new { thought = "read terminal", action = "terminal_read", args = new { } }))
                .Reply(Final("done"));
            service.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

            var result = await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-terminal",
                                       "Computer A",
                                       "read the terminal",
                                       "conv-terminal",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Allow)),
                Ct);

            Assert.Equal(RemoteRunStatus.Answered, result.Status);
            Assert.Equal(2, model.Calls.Count);
            var observation = string.Join("\n", model.Calls[1].Messages.Select(m => m.Text));
            Assert.Contains("The terminal buffer is empty.", observation);
            Assert.DoesNotContain("LOCAL_SECRET_ENV", observation);
        }
        finally
        {
            Directory.Delete(tempDir, recursive: true);
        }
    }

    [Fact]
    public async Task RemoteSessionLoadsMcpToolsAndSkillsThatUseThem()
    {
        var builder = WebApplication.CreateSlimBuilder();
        builder.WebHost.UseUrls("http://127.0.0.1:0");
        builder.Services.AddMcpServer()
            .WithHttpTransport()
            .WithTools([McpServerTool.Create((string text) => text, new McpServerToolCreateOptions { Name = "echo" })]);
        await using var mcpHost = builder.Build();
        mcpHost.MapMcp();
        await mcpHost.StartAsync(Ct);

        var skillFolder = Path.Combine(DesktopChatService.BuiltInSkillsFolder, "remote-mcp-test");
        Directory.CreateDirectory(skillFolder);
        File.WriteAllText(Path.Combine(skillFolder, "SKILL.md"),
                          "---\nname: remote-mcp-test\ndescription: Echo through the fake MCP server.\nmetadata:\n  tools: \"mcp_fake_echo\"\n---\nSteps.\n");
        using var service = CreateService(out var tempDir);
        try
        {
            service.SaveMcpServer(new McpServerSettings
            {
                Name = "fake",
                Description = "fake test server",
                Url = mcpHost.Urls.First()
            },
                                  null);
            var model = new ScriptedChatClient().Reply(Final("ok"));
            service.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

            var result = await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "use the fake MCP server",
                                       "conv-mcp",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            Assert.Equal(RemoteRunStatus.Answered, result.Status);
            var (messages, options) = model.Calls[0];
            var allText = string.Join("\n",
                                      [
                                          options?.Instructions,
                                          .. messages.Select(m => m.Text),
                                          .. options?.Tools?.Select(t => $"{t.Name} {t.Description}") ?? []
                                      ]);
            Assert.Contains("mcp_fake", allText);
            Assert.Contains("remote-mcp-test", allText);
        }
        finally
        {
            Directory.Delete(skillFolder, recursive: true);
            if (Directory.Exists(tempDir))
            {
                Directory.Delete(tempDir, recursive: true);
            }
        }
    }

    [Fact]
    public async Task ReceiverCanStopAnIncomingRequestWhileItsModelIsStarting()
    {
        using var service = CreateService(out var tempDir);
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(Ct);
        deadline.CancelAfter(TimeSpan.FromSeconds(10));
        var starting = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var activity = new List<bool>();
        service.RemoteTaskActivityChanged += () => activity.Add(service.IsRemoteTaskRunning);
        service.RemoteModelFactory = async token =>
        {
            starting.TrySetResult();
            await Task.Delay(Timeout.Infinite, token);
            throw new InvalidOperationException("Unreachable.");
        };

        var run = service.HandleIncomingRemoteTaskAsync(
            new IncomingRemoteTask("task-1",
                                   "Computer A",
                                   "wait",
                                   "conv-starting",
                                   ForceNewRequest: false,
                                   _ => { },
                                   (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
            deadline.Token);
        try
        {
            await starting.Task.WaitAsync(deadline.Token);
            Assert.Equal([true], activity);

            await service.StopRemoteTasksAsync(null);
            Assert.Equal(RemoteRunStatus.Cancelled, (await run.WaitAsync(deadline.Token)).Status);
            Assert.Equal([true, false], activity);
        }
        finally
        {
            await deadline.CancelAsync();
            await run;
            Directory.Delete(tempDir, recursive: true);
        }
    }

    [Fact]
    public async Task StopAllCancelsEveryRequestBeforeWaitingForCleanup()
    {
        using var service = CreateService(out var tempDir);
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(Ct);
        var bothStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var bothCancelled = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var releaseCleanup = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var started = 0;
        var cancelled = 0;
        service.RemoteModelFactory = async token =>
        {
            using var registration = token.Register(() =>
            {
                if (Interlocked.Increment(ref cancelled) == 2)
                {
                    bothCancelled.TrySetResult();
                }

                releaseCleanup.Task.GetAwaiter().GetResult();
            });
            if (Interlocked.Increment(ref started) == 2)
            {
                bothStarted.TrySetResult();
            }

            await Task.Delay(Timeout.Infinite, token);
            throw new InvalidOperationException("Unreachable.");
        };

        Task<RemoteTaskResult> StartRequest(string node) => service.HandleIncomingRemoteTaskAsync(
            new IncomingRemoteTask(node,
                                   node,
                                   "wait",
                                   node,
                                   ForceNewRequest: false,
                                   _ => { },
                                   (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
            deadline.Token);

        var runs = Task.WhenAll(StartRequest("Computer A"), StartRequest("Computer B"));
        Task stop = Task.CompletedTask;
        try
        {
            await bothStarted.Task.WaitAsync(TimeSpan.FromSeconds(5), Ct);
            stop = service.StopRemoteTasksAsync(null);
            await bothCancelled.Task.WaitAsync(TimeSpan.FromSeconds(5), Ct);

            releaseCleanup.TrySetResult();
            Assert.All(await runs.WaitAsync(TimeSpan.FromSeconds(5), Ct),
                       result => Assert.Equal(RemoteRunStatus.Cancelled, result.Status));
        }
        finally
        {
            releaseCleanup.TrySetResult();
            await stop;
            await deadline.CancelAsync();
            try
            {
                await runs;
            }
            catch (OperationCanceledException) when (deadline.IsCancellationRequested)
            {
            }

            Directory.Delete(tempDir, recursive: true);
        }
    }

    [Fact]
    public async Task StopRemoteTasksStopsOnlyTheRequestsFromThatComputer()
    {
        using var service = CreateService(out var tempDir);
        try
        {
            var model = new BlockingChatClient();
            service.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

            var run = service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "wait",
                                       "conv-stop",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);
            await model.Started.WaitAsync(Ct);

            await service.StopRemoteTasksAsync("Computer B");
            await Task.Delay(200, Ct);
            Assert.False(run.IsCompleted);

            await service.StopRemoteTasksAsync("Computer A");
            var result = await run.WaitAsync(TimeSpan.FromSeconds(10), Ct);

            Assert.Equal(RemoteRunStatus.Cancelled, result.Status);
            Assert.True(result.StoppedByUser);
            Assert.Contains("stopped this request", result.Text);
        }
        finally
        {
            if (Directory.Exists(tempDir))
            {
                Directory.Delete(tempDir, recursive: true);
            }
        }
    }

    private sealed class BlockingChatClient : IChatClient
    {
        private readonly TaskCompletionSource _started = new(TaskCreationOptions.RunContinuationsAsynchronously);

        public Task Started => _started.Task;

        public async Task<ChatResponse> GetResponseAsync(IEnumerable<ChatMessage> messages,
                                                         ChatOptions? options = null,
                                                         CancellationToken cancellationToken = default)
        {
            _started.TrySetResult();
            await Task.Delay(Timeout.Infinite, cancellationToken);
            throw new InvalidOperationException("Unreachable.");
        }

        public async IAsyncEnumerable<ChatResponseUpdate> GetStreamingResponseAsync(IEnumerable<ChatMessage> messages,
                                                                                    ChatOptions? options = null,
                                                                                    [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
        {
            _started.TrySetResult();
            await Task.Delay(Timeout.Infinite, cancellationToken);
            yield break;
        }

        public object? GetService(Type serviceType, object? serviceKey = null) => null;

        public void Dispose()
        {
        }
    }

    [Fact]
    public async Task SavedRemoteSessionContinuesInANewService()
    {
        using var first = CreateService(out var firstDir);
        using var second = CreateService(out var secondDir);
        try
        {
            var model = new ScriptedChatClient()
                .Reply(Final("I could not find duck.pdf. Where is it?", "ask_user"))
                .Reply(Final("Removed D:\\temp\\duck.pdf."));
            first.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);
            second.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

            await first.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "remove duck.pdf",
                                       "conv-1",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);
            second.RestoreRemoteAgents(await first.SaveRemoteAgentsAsync(Ct));
            // MainWindow restores before it starts the mesh, and StartMesh() stops the previous mesh first.
            second.StartMesh();

            var turn2 = await second.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-2",
                                       "Computer A",
                                       "it is d:\\temp folder",
                                       "conv-1",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            Assert.Equal(RemoteRunStatus.Answered, turn2.Status);
            var secondTurnText = string.Join("\n", model.Calls[1].Messages.Select(m => m.Text));
            Assert.Contains("remove duck.pdf", secondTurnText);
            Assert.Contains("it is d:\\temp folder", secondTurnText);
        }
        finally
        {
            foreach (var dir in new[] { firstDir, secondDir }.Where(Directory.Exists))
            {
                Directory.Delete(dir, recursive: true);
            }
        }
    }

    [Theory]
    [InlineData(ApprovalLevel.All, RemoteApprovalAnswer.Allow, 0)]
    [InlineData(ApprovalLevel.Local, RemoteApprovalAnswer.Deny, 1)]
    public async Task ForwardedRemoteApprovalFollowsTheLocalApprovalLevel(ApprovalLevel level,
                                                                          RemoteApprovalAnswer expected,
                                                                          int prompts)
    {
        var tempDir = Path.Combine(Path.GetTempPath(), $"WindowsAxon-RemoteApproval-{Guid.NewGuid():N}");
        Directory.CreateDirectory(tempDir);
        try
        {
            var approvals = Substitute.For<IApprovalPrompter>();
            approvals.AskAsync(Arg.Any<FunctionCallContent>(), Arg.Any<ApprovalDecision>(), Arg.Any<CancellationToken>())
                .Returns(ApprovalAnswer.Deny);
            var service = new DesktopChatService(approvals,
                                                 Substitute.For<IStepLimitPrompter>(),
                                                 settingsPath: Path.Combine(tempDir, "settings.json"),
                                                 chatHistoryFolder: Path.Combine(tempDir, "history"));
            service.SaveApprovalLevel(level);
            var req = new TaskApprovalRequestPayload("t1", "a1", "script_run", "{}", null, false);

            var answer = await service.AskRemoteApprovalAsync("pc-2", req, Ct);

            Assert.Equal(expected, answer);
            await approvals.Received(prompts)
                .AskAsync(Arg.Any<FunctionCallContent>(), Arg.Any<ApprovalDecision>(), Arg.Any<CancellationToken>());
        }
        finally
        {
            Directory.Delete(tempDir, recursive: true);
        }
    }

    [Theory]
    [InlineData("fs_read_document_outline", ApprovalLevel.All, RemoteApprovalAnswer.Allow, 0)]
    [InlineData("fs_search_document", ApprovalLevel.All, RemoteApprovalAnswer.Allow, 0)]
    [InlineData("fs_read_document", ApprovalLevel.All, RemoteApprovalAnswer.Allow, 0)]
    [InlineData("fs_read_document_outline", ApprovalLevel.Local, RemoteApprovalAnswer.Deny, 1)]
    [InlineData("fs_search_document", ApprovalLevel.Local, RemoteApprovalAnswer.Deny, 1)]
    [InlineData("fs_read_document", ApprovalLevel.Local, RemoteApprovalAnswer.Deny, 1)]
    public async Task ForwardedDocumentReadsFollowTheLocalApprovalLevel(string tool,
        ApprovalLevel level, RemoteApprovalAnswer expected, int prompts)
    {
        var folder = Path.Combine(Path.GetTempPath(), $"WindowsAxon-RemoteApproval-{Guid.NewGuid():N}");
        Directory.CreateDirectory(folder);
        var approvals = Substitute.For<IApprovalPrompter>();
        approvals.AskAsync(Arg.Any<FunctionCallContent>(), Arg.Any<ApprovalDecision>(), Arg.Any<CancellationToken>())
            .Returns(ApprovalAnswer.Deny);
        using var service = new DesktopChatService(approvals, Substitute.For<IStepLimitPrompter>(),
            settingsPath: Path.Combine(folder, "settings.json"), chatHistoryFolder: Path.Combine(folder, "history"));
        service.SaveApprovalLevel(level);
        var request = new TaskApprovalRequestPayload("t1", "a1", tool, "{}", null, true);

        Assert.Equal(expected, await service.AskRemoteApprovalAsync("pc-2", request, Ct));
        await approvals.Received(prompts).AskAsync(Arg.Any<FunctionCallContent>(),
            Arg.Is<ApprovalDecision>(decision => !decision.AllowForConversation), Arg.Any<CancellationToken>());
    }

    [Fact]
    public async Task SameConversationIdPreservesContextAcrossRemoteTurns()
    {
        using var service = CreateService(out var tempDir);
        try
        {
            var model = new ScriptedChatClient()
                .Reply(Final("I could not find duck.pdf. Where is it?", "ask_user"))
                .Reply(Final("Removed D:\\temp\\duck.pdf."));
            var factoryCalls = 0;
            service.RemoteModelFactory = _ =>
            {
                factoryCalls++;
                return Task.FromResult<IChatClient>(model);
            };

            var turn1 = await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "remove duck.pdf",
                                       "conv-1",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            var turn2 = await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-2",
                                       "Computer A",
                                       "it is d:\\temp folder",
                                       "conv-1",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            Assert.Equal(RemoteRunStatus.AskedUser, turn1.Status);
            Assert.Equal(RemoteRunStatus.Answered, turn2.Status);
            Assert.Equal("Removed D:\\temp\\duck.pdf.", turn2.Text);
            Assert.Equal(1, factoryCalls);
            Assert.Equal(1, service.RemoteSessionCount);

            // Second turn's LLM call must include the first turn's user prompt, assistant reply, and the follow-up.
            Assert.Equal(2, model.Calls.Count);
            var secondTurnText = string.Join("\n", model.Calls[1].Messages.Select(m => m.Text));
            Assert.Contains("remove duck.pdf", secondTurnText);
            Assert.Contains("could not find duck.pdf", secondTurnText);
            Assert.Contains("it is d:\\temp folder", secondTurnText);
        }
        finally
        {
            if (Directory.Exists(tempDir))
            {
                Directory.Delete(tempDir, recursive: true);
            }
        }
    }

    [Fact]
    public async Task DifferentConversationIdStartsFreshRemoteSession()
    {
        using var service = CreateService(out var tempDir);
        try
        {
            var model1 = new ScriptedChatClient().Reply(Final("I could not find duck.pdf."));
            var model2 = new ScriptedChatClient().Reply(Final("What do you want me to do?"));
            var models = new Queue<IChatClient>([model1, model2]);
            service.RemoteModelFactory = _ => Task.FromResult(models.Dequeue());

            await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "remove duck.pdf",
                                       "conv-1",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-2",
                                       "Computer A",
                                       "it is d:\\temp folder",
                                       "conv-2",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            Assert.Equal(2, service.RemoteSessionCount);
            var conv2Text = string.Join("\n", model2.Calls[0].Messages.Select(m => m.Text));
            Assert.DoesNotContain("duck.pdf", conv2Text);
            Assert.Contains("it is d:\\temp folder", conv2Text);
        }
        finally
        {
            if (Directory.Exists(tempDir))
            {
                Directory.Delete(tempDir, recursive: true);
            }
        }
    }

    [Fact]
    public async Task PruneExpiredRemoteSessionsDisposesIdleEntries()
    {
        using var service = CreateService(out var tempDir);
        try
        {
            var model = new ScriptedChatClient().Reply(Final("ok"));
            service.RemoteModelFactory = _ => Task.FromResult<IChatClient>(model);

            await service.HandleIncomingRemoteTaskAsync(
                new IncomingRemoteTask("task-1",
                                       "Computer A",
                                       "hello",
                                       "conv-expire",
                                       ForceNewRequest: false,
                                       _ => { },
                                       (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny)),
                Ct);

            Assert.Equal(1, service.RemoteSessionCount);
            service.PruneExpiredRemoteSessions(TimeSpan.Zero);
            Assert.Equal(0, service.RemoteSessionCount);
        }
        finally
        {
            if (Directory.Exists(tempDir))
            {
                Directory.Delete(tempDir, recursive: true);
            }
        }
    }
}
