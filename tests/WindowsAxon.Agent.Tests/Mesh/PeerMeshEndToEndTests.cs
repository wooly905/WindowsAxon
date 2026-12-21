using System.Net;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text.Json;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.PeerToPeer.Consensus;
using WindowsAxon.Mesh.PeerToPeer;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class PeerMeshEndToEndTests
{
    [Theory]
    [InlineData("other-cluster", false)]
    [InlineData("shared-cluster", true)]
    public async Task RaftConnectionRejectsClusterOrVoterListMismatch(string remoteCluster,
                                                                       bool differentVoters)
    {
        var options = CreateTestOptions(NextTestPort());
        await using var nodeA = new PeerMeshNode("Raft A",
                                                 "mismatch-test-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options,
                                                 nodeId: "A");
        await using var nodeB = new PeerMeshNode("Raft B",
                                                 "mismatch-test-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options,
                                                 nodeId: "B");
        nodeA.ConfigureRaft("shared-cluster", ["A", "B"],
                            (_, _) => Task.CompletedTask,
                            (_, _, _) => Task.CompletedTask,
                            (_, _, _) => Task.CompletedTask);
        nodeB.ConfigureRaft(remoteCluster, differentVoters ? ["A", "B", "C"] : ["A", "B"],
                            (_, _) => Task.CompletedTask,
                            (_, _, _) => Task.CompletedTask,
                            (_, _, _) => Task.CompletedTask);
        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.PeerInfos.Any(peer => peer.NodeId == "B"));

        await Assert.ThrowsAsync<InvalidOperationException>(() => nodeA.SendRaftAsync(
            new RaftMessage(RaftMessageType.PreVote, "A", "B", 1),
            TestContext.Current.CancellationToken));
    }

    [Fact]
    public async Task LaggingVoterInstallsSnapshotAfterRejoining()
    {
        var options = CreateTestOptions(NextTestPort());
        var voters = new[] { "snapshot-a", "snapshot-b", "snapshot-c" };
        var folder = Path.Combine(Path.GetTempPath(), $"WindowsAxon-raft-snapshot-{Guid.NewGuid():N}");
        var nodes = new PeerMeshNode[3];
        var services = new RaftService[3];
        var active = new bool[3];

        string SnapshotPath(int index) => Path.Combine(folder, voters[index], "raft.snapshot");

        void CreateVoter(int index)
        {
            nodes[index] = new PeerMeshNode($"Snapshot {index}",
                                            "snapshot-test-key",
                                            (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                            options,
                                            nodeId: voters[index]);
            services[index] = new RaftService(nodes[index],
                                              "snapshot-cluster",
                                              voters,
                                              Path.Combine(folder, voters[index]),
                                              electionTimeoutMs: 2000 + index * 350);
            nodes[index].Start();
            services[index].Start();
            active[index] = true;
        }

        static async Task<PublishLatestResponse> PublishWithLeaderAsync(RaftService publisher,
                                                                        int value,
                                                                        CancellationToken cancellationToken)
        {
            var payload = JsonSerializer.SerializeToElement(value);

            while (true)
            {
                var response = await publisher.PublishAsync(payload, cancellationToken);

                if (response.Error != "NO_LEADER")
                {
                    Assert.True(response.Success, response.Error);

                    return response;
                }

                await Task.Delay(50, cancellationToken);
            }
        }

        try
        {
            for (var i = 0; i < 3; i++)
            {
                CreateVoter(i);
            }

            var leader = -1;
            await WaitUntilAsync(() =>
            {
                leader = Array.FindIndex(services, service => service.IsReady);

                return leader >= 0;
            }, timeoutMs: 15000);
            var publisher = services[leader];
            using var deadline = CancellationTokenSource.CreateLinkedTokenSource(TestContext.Current.CancellationToken);
            deadline.CancelAfter(TimeSpan.FromSeconds(45));
            var checkpoint = await PublishWithLeaderAsync(publisher, -1, deadline.Token);
            await WaitUntilAsync(() => services.All(service => service.LastApplied >= checkpoint.Index),
                                 timeoutMs: 15000);

            var lagging = (leader + 1) % 3;
            await services[lagging].DisposeAsync();
            await nodes[lagging].DisposeAsync();
            active[lagging] = false;
            PublishLatestResponse published = new(false, 0);

            for (var value = 0; value < 70; value++)
            {
                published = await PublishWithLeaderAsync(publisher, value, deadline.Token);
            }

            // Either remaining voter can lead the snapshot transfer after a new election.
            await WaitUntilAsync(() => Enumerable.Range(0, voters.Length).Where(index => active[index])
                .All(index => File.Exists(SnapshotPath(index))), timeoutMs: 15000);
            CreateVoter(lagging);
            var snapshotPath = SnapshotPath(lagging);
            await WaitUntilAsync(() => services[lagging].LastApplied >= published.Index
                                       && File.Exists(snapshotPath),
                                 timeoutMs: 20000);
            await services[lagging].DisposeAsync();
            await nodes[lagging].DisposeAsync();
            active[lagging] = false;

            var recovered = new RaftFileStore(Path.Combine(folder, voters[lagging]),
                                              "snapshot-cluster",
                                              voters[lagging],
                                              RaftMembership.Hash(voters)).Load();
            Assert.NotNull(recovered.Snapshot);
            Assert.True(recovered.Snapshot.LastIncludedIndex > 0);
            var result = new LatestResultState();
            result.Restore(recovered.Snapshot.Result);
            var restoredCore = new RaftCore(voters[lagging], voters, 2000, 500, recovered.State);

            foreach (var entry in restoredCore.Tick(0).AppliedEntries)
            {
                result.Apply(entry);
            }

            Assert.Equal("69", result.ResultJson);
        }
        finally
        {
            for (var i = 0; i < 3; i++)
            {
                if (active[i])
                {
                    await services[i].DisposeAsync();
                    await nodes[i].DisposeAsync();
                }
            }

            if (Directory.Exists(folder))
            {
                Directory.Delete(folder, recursive: true);
            }
        }
    }

    [Fact]
    public async Task ThreeVotersPublishReadAndElectAfterLeaderStops()
    {
        var options = CreateTestOptions(NextTestPort());
        var voters = new[] { "voter-a", "voter-b", "voter-c" };
        var folder = Path.Combine(Path.GetTempPath(), $"WindowsAxon-raft-e2e-{Guid.NewGuid():N}");
        var nodes = voters.Select((id, i) => new PeerMeshNode($"Computer {i}",
                                                               "consensus-test-key",
                                                               (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                               options,
                                                               nodeId: id)).ToArray();
        var services = nodes.Select((node, i) => new RaftService(node,
                                                                  "test-cluster",
                                                                  voters,
                                                                  Path.Combine(folder, voters[i]),
                                                                  electionTimeoutMs: 2000 + i * 350)).ToArray();
        var stopped = -1;

        try
        {
            foreach (var node in nodes)
            {
                node.Start();
            }

            foreach (var service in services)
            {
                service.Start();
            }

            await WaitUntilAsync(() => services.Count(service => service.IsReady) == 1,
                                 timeoutMs: 15000);
            var firstLeader = Array.FindIndex(services, service => service.Role == RaftRole.Leader);
            var publisher = (firstLeader + 1) % 3;
            using var tooLarge = JsonDocument.Parse(JsonSerializer.Serialize(new string('x', 65_536)));
            var rejected = await services[publisher].PublishAsync(tooLarge.RootElement,
                                                                   TestContext.Current.CancellationToken);
            Assert.False(rejected.Success);
            Assert.Contains("64 KB", rejected.Error);
            using var result = JsonDocument.Parse("{\"answer\":42}");
            var published = await services[publisher].PublishAsync(result.RootElement,
                                                                     TestContext.Current.CancellationToken);
            Assert.True(published.Success, published.Error);
            var latest = await services[(publisher + 1) % 3].GetLatestAsync(TestContext.Current.CancellationToken);
            Assert.Equal(42, latest?.GetProperty("answer").GetInt32());

            var registered = await nodes[publisher].InvokeConsensusRpcAsync(
                voters[firstLeader],
                "result.register_client",
                JsonSerializer.SerializeToElement(new RegisterClientRequest("retry-client"), MeshEnvelope.JsonOptions),
                cancellationToken: TestContext.Current.CancellationToken);
            Assert.True(registered.Success, registered.Error);
            var clientId = registered.Payload.GetProperty("clientId").GetInt64();
            var retryPayload = JsonSerializer.SerializeToElement(
                new PublishLatestRequest(clientId, 1, JsonSerializer.SerializeToElement(new { answer = 43 })),
                MeshEnvelope.JsonOptions);
            var firstPublish = await nodes[publisher].InvokeConsensusRpcAsync(
                voters[firstLeader],
                "result.publish_latest",
                retryPayload,
                cancellationToken: TestContext.Current.CancellationToken);
            Assert.True(firstPublish.Success, firstPublish.Error);
            var firstIndex = firstPublish.Payload.GetProperty("index").GetInt64();

            await services[firstLeader].DisposeAsync();
            await nodes[firstLeader].DisposeAsync();
            stopped = firstLeader;
            await WaitUntilAsync(() => services.Where((_, i) => i != stopped)
                                               .Count(service => service.IsReady) == 1,
                                 timeoutMs: 15000);
            var newLeader = Enumerable.Range(0, 3)
                .First(i => i != stopped && services[i].IsReady);
            var retryCaller = Enumerable.Range(0, 3).First(i => i != stopped && i != newLeader);
            var retried = await nodes[retryCaller].InvokeConsensusRpcAsync(
                voters[newLeader],
                "result.publish_latest",
                retryPayload,
                cancellationToken: TestContext.Current.CancellationToken);
            Assert.True(retried.Success, retried.Error);
            Assert.Equal(firstIndex, retried.Payload.GetProperty("index").GetInt64());
            var afterFailover = await services[newLeader].GetLatestAsync(TestContext.Current.CancellationToken);
            Assert.Equal(43, afterFailover?.GetProperty("answer").GetInt32());
        }
        finally
        {
            for (var i = 0; i < nodes.Length; i++)
            {
                if (i != stopped)
                {
                    await services[i].DisposeAsync();
                    await nodes[i].DisposeAsync();
                }
            }

            if (Directory.Exists(folder))
            {
                Directory.Delete(folder, recursive: true);
            }
        }
    }

    [Fact]
    public async Task TimedOutPublishRetriesAfterQuorumReturns()
    {
        var options = CreateTestOptions(NextTestPort());
        var voters = new[] { "retry-a", "retry-b", "retry-c" };
        var folder = Path.Combine(Path.GetTempPath(), $"WindowsAxon-raft-retry-{Guid.NewGuid():N}");
        var nodes = new PeerMeshNode[3];
        var services = new RaftService[3];
        var active = new bool[3];

        void CreateVoter(int index)
        {
            nodes[index] = new PeerMeshNode($"Retry {index}",
                                            "retry-test-key",
                                            (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                            options,
                                            nodeId: voters[index]);
            services[index] = new RaftService(nodes[index],
                                              "retry-cluster",
                                              voters,
                                              Path.Combine(folder, voters[index]),
                                              electionTimeoutMs: 4000 + index * 500);
            nodes[index].Start();
            services[index].Start();
            active[index] = true;
        }

        try
        {
            for (var index = 0; index < 3; index++)
            {
                CreateVoter(index);
            }

            await WaitUntilAsync(() => services.Count(service => service.IsReady) == 1, timeoutMs: 15000);
            var leader = Array.FindIndex(services, service => service.IsReady);
            var first = await services[leader].PublishAsync(JsonSerializer.SerializeToElement(1),
                                                            TestContext.Current.CancellationToken);
            Assert.True(first.Success, first.Error);

            for (var index = 0; index < 3; index++)
            {
                if (index == leader)
                {
                    continue;
                }

                await services[index].DisposeAsync();
                await nodes[index].DisposeAsync();
                active[index] = false;
            }

            var unknown = await services[leader].PublishAsync(JsonSerializer.SerializeToElement(2),
                                                              TestContext.Current.CancellationToken);
            Assert.False(unknown.Success);
            Assert.Equal("RESULT_UNKNOWN", unknown.Error);

            for (var index = 0; index < 3; index++)
            {
                if (index != leader)
                {
                    CreateVoter(index);
                }
            }

            await WaitUntilAsync(() => services.Count(service => service.IsReady) == 1, timeoutMs: 20000);
            var retried = await services[leader].PublishAsync(JsonSerializer.SerializeToElement(2),
                                                              TestContext.Current.CancellationToken);
            Assert.True(retried.Success, retried.Error);
            var latest = await services[leader].GetLatestAsync(TestContext.Current.CancellationToken);
            Assert.Equal(2, latest?.GetInt32());
        }
        finally
        {
            for (var index = 0; index < 3; index++)
            {
                if (active[index])
                {
                    await services[index].DisposeAsync();
                    await nodes[index].DisposeAsync();
                }
            }

            if (Directory.Exists(folder))
            {
                Directory.Delete(folder, recursive: true);
            }
        }
    }

    private static int NextTestPort()
    {
        using var udp = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        return ((IPEndPoint)udp.Client.LocalEndPoint!).Port;
    }

    private static PeerMeshOptions CreateTestOptions(int port) => new()
    {
        DiscoveryPort = port,
        BeaconInterval = TimeSpan.FromMilliseconds(250),
        PeerTimeout = TimeSpan.FromSeconds(3),
        LoopbackOnly = true,
    };

    [Fact]
    public async Task SamePairKeyDiscoversDispatchesStreamsToolAndForwardsApproval()
    {
        var port = NextTestPort();
        var options = CreateTestOptions(port);
        var toolsObserved = new List<string>();
        TaskApprovalRequestPayload? observedApproval = null;

        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "team-secret-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "unused", 0)),
                                                 options);

        await using var nodeB = new PeerMeshNode("Computer B",
                                                 "team-secret-key",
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
                                                                                 $"Free space: 120 GB (caller={task.CallerNode}, approval={answer}, prompt={task.Prompt})",
                                                                                 2);
                                                 },
                                                 options);

        nodeA.Start();
        nodeB.Start();

        await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B") && nodeB.OnlinePeers.Contains("Computer A"));

        var ct = TestContext.Current.CancellationToken;
        var result = await nodeA.RunRemoteTaskAsync("Computer B",
                                                    "show me your harddrive free space",
                                                    "conv-p2p-1",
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
        Assert.Contains("caller=Computer A", result.Text);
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
        var options = CreateTestOptions(NextTestPort());
        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "team-secret-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "unused", 0)),
                                                 options);
        await using var nodeB = new PeerMeshNode("Computer B",
                                                 "team-secret-key",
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
                                                 },
                                                 options);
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
    public async Task DifferentPairKeyDoesNotDiscoverAndRejectsDirectConnection()
    {
        var port = NextTestPort();
        var options = CreateTestOptions(port);

        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "pair-key-alpha",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "ok", 1)),
                                                 options);

        await using var nodeB = new PeerMeshNode("Computer B",
                                                 "pair-key-beta",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "ok", 1)),
                                                 options);

        nodeA.Start();
        nodeB.Start();

        await Task.Delay(700, TestContext.Current.CancellationToken);

        Assert.Equal(["Computer A"], nodeA.OnlinePeers);
        Assert.Equal(["Computer B"], nodeB.OnlinePeers);

        // Even if an attacker connects directly to nodeB's TCP port with the wrong pair key, the handshake fails.
        using var tcp = new TcpClient();
        await tcp.ConnectAsync(IPAddress.Loopback, nodeB.ListeningPort, TestContext.Current.CancellationToken);
        using var wrongCrypto = new PairKeyCrypto("pair-key-alpha");
        var ex = await Record.ExceptionAsync(() => EncryptedJsonChannel.ConnectClientAsync(tcp.GetStream(),
                                                                                           wrongCrypto,
                                                                                           TestContext.Current.CancellationToken));
        Assert.NotNull(ex);
        Assert.True(ex is EndOfStreamException or IOException or CryptographicException);
    }

    [Fact]
    public async Task CancellingOnCallerCancelsExecutionOnTarget()
    {
        var port = NextTestPort();
        var options = CreateTestOptions(port);
        var targetStarted = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var targetCancelled = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "cancel-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options);

        await using var nodeB = new PeerMeshNode("Computer B",
                                                 "cancel-key",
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
                                                 },
                                                 options);

        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B"));

        using var cts = new CancellationTokenSource();
        var runTask = nodeA.RunRemoteTaskAsync("Computer B",
                                               "long task",
                                               "conv-p2p-cancel",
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
    public async Task FailsPromptlyWhenTargetDisconnectsMidTaskAndRemovesPeerOnLeave()
    {
        var port = NextTestPort();
        var options = CreateTestOptions(port);
        var started = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "disconnect-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options);

        var nodeB = new PeerMeshNode("Computer B",
                                     "disconnect-key",
                                     async (_, ct) =>
                                     {
                                         started.TrySetResult();
                                         await Task.Delay(TimeSpan.FromSeconds(30), ct);
                                         return new RemoteTaskResult(RemoteRunStatus.Answered, "", 0);
                                     },
                                     options);

        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B"));

        var testCt = TestContext.Current.CancellationToken;
        var runTask = nodeA.RunRemoteTaskAsync("Computer B",
                                               "work",
                                               "conv-p2p-disconnect",
                                               false,
                                               _ => { },
                                               (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                               testCt);

        await started.Task.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        await nodeB.DisposeAsync();

        var result = await runTask.WaitAsync(TimeSpan.FromSeconds(5), testCt);
        Assert.Equal(RemoteRunStatus.Failed, result.Status);
        Assert.Contains("disconnected", result.Text, StringComparison.OrdinalIgnoreCase);

        await WaitUntilAsync(() => !nodeA.OnlinePeers.Contains("Computer B"));
    }

    [Fact]
    public async Task DuplicateNodeNamesAreDisambiguatedAndCallable()
    {
        var port = NextTestPort();
        var options = CreateTestOptions(port);

        await using var node1 = new PeerMeshNode("Workstation",
                                                 "dup-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "from-node-1", 1)),
                                                 options);

        await using var node2 = new PeerMeshNode("Workstation",
                                                 "dup-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "from-node-2", 1)),
                                                 options);

        node1.Start();
        node2.Start();

        await WaitUntilAsync(() => node1.OnlinePeers.Count == 2 && node2.OnlinePeers.Count == 2);

        Assert.NotEqual(node1.NodeName, node2.NodeName);
        Assert.StartsWith("Workstation (", node1.NodeName, StringComparison.Ordinal);
        Assert.StartsWith("Workstation (", node2.NodeName, StringComparison.Ordinal);

        var otherPeer = node1.OnlinePeers.Single(p => !string.Equals(p, node1.NodeName, StringComparison.OrdinalIgnoreCase));
        var result = await node1.RunRemoteTaskAsync(otherPeer,
                                                    "ping",
                                                    "conv-p2p-dup",
                                                    false,
                                                    _ => { },
                                                    (_, _) => Task.FromResult(RemoteApprovalAnswer.Deny),
                                                    TestContext.Current.CancellationToken);

        Assert.Equal(RemoteRunStatus.Answered, result.Status);
        Assert.Equal("from-node-2", result.Text);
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
}
