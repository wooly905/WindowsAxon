using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Text.Json;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using WindowsAxon.Agent.Tests.Fakes;
using WindowsAxon.App;
using WindowsAxon.Hub;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;
using WindowsAxon.Mesh.PeerToPeer;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class MeshInfrastructureTests : IDisposable
{
    private readonly string _tempDir = Path.Combine(Path.GetTempPath(), $"windowsaxon-mesh-infra-{Guid.NewGuid():N}");

    public MeshInfrastructureTests()
    {
        Directory.CreateDirectory(_tempDir);
    }

    [Fact]
    public async Task PeerToPeerSupportsCapabilitiesRpcBroadcastJobsArtifactsAndMultiChunkFileTransfer()
    {
        var port = NextTestPort();
        var options = new PeerMeshOptions
        {
            DiscoveryPort = port,
            BeaconInterval = TimeSpan.FromMilliseconds(200),
            PeerTimeout = TimeSpan.FromSeconds(4),
            LoopbackOnly = true,
        };

        var capsA = new PeerCapabilities([MeshServiceNames.AgentTask, MeshServiceNames.FileTransfer], OsDescription: "Windows-A");
        var capsB = new PeerCapabilities([MeshServiceNames.AgentTask, MeshServiceNames.FileTransfer, MeshServiceNames.Jobs, MeshServiceNames.ArtifactFetch],
                                         OsDescription: "Windows-B");

        await using var nodeA = new PeerMeshNode("Computer A",
                                                 "infra-p2p-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options,
                                                 capsA);
        await using var nodeB = new PeerMeshNode("Computer B",
                                                 "infra-p2p-key",
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 options,
                                                 capsB);

        var ct = TestContext.Current.CancellationToken;
        var receiveFolderB = Path.Combine(_tempDir, "recv-b-p2p");
        var artifactFolderB = Path.Combine(_tempDir, "artifacts-b-p2p");
        var filesA = new FileTransferService(nodeA, Path.Combine(_tempDir, "recv-a-p2p"));
        var filesB = new FileTransferService(nodeB, receiveFolderB);
        var artifactsA = new ArtifactService(nodeA, new ArtifactStore(Path.Combine(_tempDir, "artifacts-a-p2p")));
        var artifactsB = new ArtifactService(nodeB, new ArtifactStore(artifactFolderB));
        using var jobsA = new MeshJobService(nodeA);
        using var jobsB = new MeshJobService(nodeB);

        // Register RPC, Broadcast, and Job worker on B.
        nodeB.RegisterRpcHandler("math.double", async (rpc, token) =>
        {
            var value = rpc.Payload.GetProperty("n").GetInt32();
            await rpc.SendEventAsync("progress", JsonSerializer.SerializeToElement(new { step = 1 }), token);
            return RpcResult.Ok(new { result = value * 2, trace = rpc.Context.TraceId, hops = rpc.Context.HopCount });
        });

        var broadcastReceived = new TaskCompletionSource<IncomingBroadcast>(TaskCreationOptions.RunContinuationsAsynchronously);
        nodeB.RegisterBroadcastHandler("ping.all", (b, _) =>
        {
            broadcastReceived.TrySetResult(b);
            return Task.CompletedTask;
        });

        jobsB.RegisterWorker("slow.sum", async (job, token) =>
        {
            job.ReportProgress("halfway");
            await Task.Delay(50, token);
            var a = job.Payload.GetProperty("a").GetInt32();
            var b = job.Payload.GetProperty("b").GetInt32();
            return JsonSerializer.SerializeToElement(new { sum = a + b });
        });

        var receivedFileTcs = new TaskCompletionSource<ReceivedFileInfo>(TaskCreationOptions.RunContinuationsAsynchronously);
        filesB.FileReceived += info => receivedFileTcs.TrySetResult(info);

        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.PeerInfos.Any(p => p.DisplayName == "Computer B")
                                   && nodeB.PeerInfos.Any(p => p.DisplayName == "Computer A"));

        // 1. Capabilities advertised in PeerInfo.
        var infoB = nodeA.PeerInfos.Single(p => p.DisplayName == "Computer B");
        Assert.Contains(MeshServiceNames.FileTransfer, infoB.Capabilities.Services);
        Assert.Equal("Windows-B", infoB.Capabilities.OsDescription);

        // 2. Generic RPC + progress event + TraceId + HopCount.
        var events = new List<string>();
        var rpcRes = await nodeA.InvokeRpcAsync("Computer B",
                                                "math.double",
                                                JsonSerializer.SerializeToElement(new { n = 21 }),
                                                onEvent: (name, _) => events.Add(name),
                                                cancellationToken: ct);
        Assert.True(rpcRes.Success);
        Assert.Equal(42, rpcRes.Payload.GetProperty("result").GetInt32());
        Assert.Equal(0, rpcRes.Payload.GetProperty("hops").GetInt32());
        Assert.Contains("progress", events);

        // 3. HopCount limit blocks infinite A->B->A recursion.
        var maxHopContext = new MeshCallContext("Computer A", "trace-loop", MeshCallContext.DefaultMaxHops);
        await Assert.ThrowsAsync<InvalidOperationException>(() =>
            nodeA.InvokeRpcAsync("Computer B", "math.double", MeshEnvelope.EmptyObject, context: maxHopContext, cancellationToken: ct));

        // 4. Broadcast.
        await nodeA.BroadcastAsync("ping.all", JsonSerializer.SerializeToElement(new { msg = "hello" }), cancellationToken: ct);
        var broadcast = await broadcastReceived.Task.WaitAsync(TimeSpan.FromSeconds(5), ct);
        Assert.Equal("Computer A", broadcast.Context.CallerNode);
        Assert.Equal("hello", broadcast.Payload.GetProperty("msg").GetString());

        // 5. Async Job lifecycle.
        var jobId = await jobsA.StartJobAsync("Computer B",
                                              "slow.sum",
                                              JsonSerializer.SerializeToElement(new { a = 17, b = 25 }),
                                              cancellationToken: ct);
        var progressSeen = new List<string>();
        var finalJob = await jobsA.WaitForJobAsync("Computer B",
                                                   jobId,
                                                   pollInterval: TimeSpan.FromMilliseconds(20),
                                                   onProgress: p => progressSeen.Add(p),
                                                   cancellationToken: ct);
        Assert.Equal(MeshJobState.Completed, finalJob.State);
        Assert.Equal(42, finalJob.Result!.Value.GetProperty("sum").GetInt32());

        // 6. Multi-chunk file transfer (> 2 chunks of 256 KB) + collision auto-numbering.
        var srcPath = Path.Combine(_tempDir, "duck.pdf");
        var payload = new byte[600 * 1024];
        Random.Shared.NextBytes(payload);
        await File.WriteAllBytesAsync(srcPath, payload, ct);

        var transfer1 = await filesA.SendFileAsync("Computer B", srcPath, cancellationToken: ct);
        var received1 = await receivedFileTcs.Task.WaitAsync(TimeSpan.FromSeconds(5), ct);
        Assert.Equal("duck.pdf", transfer1.FileName);
        Assert.Equal(payload.Length, transfer1.BytesTransferred);
        Assert.Equal(received1.SavedPath, transfer1.SavedPath);
        Assert.Equal(payload, await File.ReadAllBytesAsync(transfer1.SavedPath, ct));

        // Second transfer of same filename auto-renames to duck (1).pdf without overwriting.
        var transfer2 = await filesA.SendFileAsync("Computer B", srcPath, cancellationToken: ct);
        Assert.EndsWith("duck (1).pdf", transfer2.SavedPath, StringComparison.OrdinalIgnoreCase);
        Assert.True(File.Exists(transfer1.SavedPath));
        Assert.True(File.Exists(transfer2.SavedPath));

        // destinationPath saves into the given remote folder, creating it if missing.
        var customFolder = Path.Combine(_tempDir, "custom-dest", "inbox");
        var transfer3 = await filesA.SendFileAsync("Computer B", srcPath, customFolder, cancellationToken: ct);
        Assert.Equal(Path.Combine(customFolder, "duck.pdf"), transfer3.SavedPath);
        Assert.Equal(payload, await File.ReadAllBytesAsync(transfer3.SavedPath, ct));

        // A relative destinationPath is rejected by the receiver, which reports the failure locally.
        var failureTcs = new TaskCompletionSource<FileReceiveFailure>(TaskCreationOptions.RunContinuationsAsynchronously);
        filesB.FileReceiveFailed += f => failureTcs.TrySetResult(f);
        await Assert.ThrowsAsync<InvalidOperationException>(() => filesA.SendFileAsync("Computer B", srcPath, "relative\\dir", cancellationToken: ct));
        var failure = await failureTcs.Task.WaitAsync(TimeSpan.FromSeconds(5), ct);
        Assert.Equal("Computer A", failure.CallerNode);
        Assert.Equal("duck.pdf", failure.FileName);
        Assert.Contains("not an absolute folder path", failure.Error);

        // 7. Cross-node Artifact publish + pull over Stream.
        var handle = await artifactsB.PublishFileAsync(transfer1.SavedPath, "report.pdf", ct);
        Assert.True(ArtifactHandle.TryParse(handle, out var host, out _));
        Assert.Equal("Computer B", host);

        var pulledPath = Path.Combine(_tempDir, "pulled-report.pdf");
        var fetchedMeta = await artifactsA.FetchAsync(handle, pulledPath, cancellationToken: ct);
        Assert.Equal("report.pdf", fetchedMeta.FileName);
        Assert.Equal(payload, await File.ReadAllBytesAsync(pulledPath, ct));
    }

    [Fact]
    public async Task CentralServerRelaysRpcStreamFileTransferAndStaysBackwardCompatibleWithLegacyClient()
    {
        await using var hub = await TestHubServer.StartAsync();
        var ct = TestContext.Current.CancellationToken;

        // Legacy client sends old RegisterPayload with only NodeName (no NodeId, no Capabilities).
        using var legacySocket = new ClientWebSocket();
        await legacySocket.ConnectAsync(hub.WebSocketUri, ct);
        using var legacyChannel = new WebSocketJsonChannel(legacySocket);
        await legacyChannel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.Register, new { nodeName = "LegacyPC" }), ct);
        var legacyReg = await legacyChannel.ReceiveAsync(ct);
        Assert.NotNull(legacyReg);
        Assert.Equal(MeshMessageTypes.Registered, legacyReg.Type);
        Assert.Contains("LegacyPC", legacyReg.DeserializePayload<RegisteredPayload>()!.Peers);

        // Two modern HubMeshNode nodes connected to the same Hub.
        await using var clientA = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer A",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 new PeerCapabilities([MeshServiceNames.AgentTask, MeshServiceNames.FileTransfer]));
        await using var clientB = new HubMeshNode(hub.WebSocketUri,
                                                 "Computer B",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                 new PeerCapabilities([MeshServiceNames.AgentTask, MeshServiceNames.FileTransfer]));

        var filesA = new FileTransferService(clientA, Path.Combine(_tempDir, "hub-recv-a"));
        var filesB = new FileTransferService(clientB, Path.Combine(_tempDir, "hub-recv-b"));
        var receivedTcs = new TaskCompletionSource<ReceivedFileInfo>(TaskCreationOptions.RunContinuationsAsynchronously);
        filesB.FileReceived += info => receivedTcs.TrySetResult(info);

        clientB.RegisterRpcHandler("echo", (rpc, _) => Task.FromResult(RpcResult.Ok(rpc.Payload)));

        clientA.Start();
        clientB.Start();
        await WaitUntilAsync(() => clientA.OnlinePeers.Contains("Computer B") && clientA.OnlinePeers.Contains("LegacyPC"));

        // Modern node sees LegacyPC with default capabilities.
        var legacyInfo = clientA.PeerInfos.Single(p => p.DisplayName == "LegacyPC");
        Assert.Contains(MeshServiceNames.AgentTask, legacyInfo.Capabilities.Services);

        // RPC over Hub.
        var echo = await clientA.InvokeRpcAsync("Computer B",
                                                "echo",
                                                JsonSerializer.SerializeToElement(new { text = "via-hub" }),
                                                cancellationToken: ct);
        Assert.True(echo.Success);
        Assert.Equal("via-hub", echo.Payload.GetProperty("text").GetString());

        // Multi-chunk file transfer over Hub.
        var srcPath = Path.Combine(_tempDir, "hub-doc.pdf");
        var bytes = new byte[550 * 1024];
        Random.Shared.NextBytes(bytes);
        await File.WriteAllBytesAsync(srcPath, bytes, ct);

        var sent = await filesA.SendFileAsync("Computer B", srcPath, cancellationToken: ct);
        var received = await receivedTcs.Task.WaitAsync(TimeSpan.FromSeconds(5), ct);
        Assert.Equal("Computer A", received.CallerNode);
        Assert.Equal(bytes.Length, sent.BytesTransferred);
        Assert.Equal(bytes, await File.ReadAllBytesAsync(received.SavedPath, ct));
    }

    private static readonly Func<IncomingRemoteTask, CancellationToken, Task<RemoteTaskResult>> NoRemoteTask =
        (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0));

    [Fact]
    public async Task HubSendsLargeFileAsParallelBinarySegmentsAndRebuildsIt()
    {
        await using var hub = await TestHubServer.StartAsync();
        var ct = TestContext.Current.CancellationToken;
        var caps = new PeerCapabilities([MeshServiceNames.FileTransfer, MeshServiceNames.FileTransferSegments]);
        await using var clientA = new HubMeshNode(hub.WebSocketUri, "Computer A", null, NoRemoteTask, caps);
        await using var clientB = new HubMeshNode(hub.WebSocketUri, "Computer B", null, NoRemoteTask, caps);
        var filesA = new FileTransferService(clientA, Path.Combine(_tempDir, "seg-recv-a"));
        var filesB = new FileTransferService(clientB, Path.Combine(_tempDir, "seg-recv-b"));
        TaskCompletionSource<ReceivedFileInfo> receivedTcs = new(TaskCreationOptions.RunContinuationsAsynchronously);
        filesB.FileReceived += info => receivedTcs.TrySetResult(info);
        clientA.Start();
        clientB.Start();

        bool IsBinaryReadyB(PeerInfo p) => p.DisplayName == "Computer B"
                                           && p.Capabilities.Services.Contains(MeshServiceNames.BinaryStreams);
        await WaitUntilAsync(() => clientA.PeerInfos.Any(IsBinaryReadyB));

        // Not a multiple of the 256 KB chunk, so the last segment is short.
        var srcPath = Path.Combine(_tempDir, "big.bin");
        var bytes = new byte[40 * 1024 * 1024 + 12345];
        Random.Shared.NextBytes(bytes);
        await File.WriteAllBytesAsync(srcPath, bytes, ct);
        var expectedSha = Convert.ToHexStringLower(System.Security.Cryptography.SHA256.HashData(bytes));

        var destination = Path.Combine(_tempDir, "seg-dest");
        long lastProgress = 0;
        var sent = await filesA.SendFileAsync("Computer B",
                                              srcPath,
                                              destination,
                                              onProgress: (done, _) => lastProgress = done,
                                              cancellationToken: ct);
        var received = await receivedTcs.Task.WaitAsync(TimeSpan.FromSeconds(10), ct);

        Assert.Equal(bytes.Length, sent.BytesTransferred);
        Assert.Equal(bytes.Length, lastProgress);
        Assert.Equal(Path.Combine(destination, "big.bin"), sent.SavedPath);
        Assert.Equal(received.SavedPath, sent.SavedPath);
        Assert.Equal(expectedSha, sent.Sha256);
        Assert.Equal(expectedSha, received.Sha256);
        Assert.Equal(bytes, await File.ReadAllBytesAsync(sent.SavedPath, ct));
        Assert.Empty(Directory.GetFiles(destination, "*.part"));

        // A second send of the same name gets a numbered suffix.
        var again = await filesA.SendFileAsync("Computer B", srcPath, destination, cancellationToken: ct);
        Assert.EndsWith("big (1).bin", again.SavedPath, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public async Task HubSegmentedSendReportsReceiverRejectionOnce()
    {
        await using var hub = await TestHubServer.StartAsync();
        var ct = TestContext.Current.CancellationToken;
        var caps = new PeerCapabilities([MeshServiceNames.FileTransfer, MeshServiceNames.FileTransferSegments]);
        await using var clientA = new HubMeshNode(hub.WebSocketUri, "Computer A", null, NoRemoteTask, caps);
        await using var clientB = new HubMeshNode(hub.WebSocketUri, "Computer B", null, NoRemoteTask, caps);
        var filesA = new FileTransferService(clientA, Path.Combine(_tempDir, "rej-recv-a"));
        var filesB = new FileTransferService(clientB, Path.Combine(_tempDir, "rej-recv-b"));
        var failures = new List<FileReceiveFailure>();
        filesB.FileReceiveFailed += f =>
        {
            lock (failures)
            {
                failures.Add(f);
            }
        };
        clientA.Start();
        clientB.Start();
        await WaitUntilAsync(() => clientA.PeerInfos.Any(p => p.DisplayName == "Computer B"));

        var srcPath = Path.Combine(_tempDir, "reject.bin");
        await File.WriteAllBytesAsync(srcPath, new byte[20 * 1024 * 1024], ct);

        Task SendToRelativeFolder() => filesA.SendFileAsync("Computer B",
                                                            srcPath,
                                                            "relative\\dir",
                                                            cancellationToken: ct);
        var ex = await Assert.ThrowsAsync<InvalidOperationException>(SendToRelativeFolder);
        Assert.Contains("not an absolute folder path", ex.Message);
        await Task.Delay(300, ct);
        var failure = Assert.Single(failures);
        Assert.Contains("not an absolute folder path", failure.Error);
    }

    [Fact]
    public async Task PeerToPeerSendsLargeFileAsParallelSegments()
    {
        var options = new PeerMeshOptions
        {
            DiscoveryPort = NextTestPort(),
            BeaconInterval = TimeSpan.FromMilliseconds(200),
            PeerTimeout = TimeSpan.FromSeconds(4),
            LoopbackOnly = true,
        };
        var caps = new PeerCapabilities([MeshServiceNames.FileTransfer, MeshServiceNames.FileTransferSegments]);
        await using var nodeA = new PeerMeshNode("Computer A", "seg-p2p-key", NoRemoteTask, options, caps);
        await using var nodeB = new PeerMeshNode("Computer B", "seg-p2p-key", NoRemoteTask, options, caps);
        var ct = TestContext.Current.CancellationToken;
        var filesA = new FileTransferService(nodeA, Path.Combine(_tempDir, "p2p-seg-a"));
        var filesB = new FileTransferService(nodeB, Path.Combine(_tempDir, "p2p-seg-b"));
        nodeA.Start();
        nodeB.Start();
        await WaitUntilAsync(() => nodeA.PeerInfos.Any(p => p.DisplayName == "Computer B")
                                   && nodeB.PeerInfos.Any(p => p.DisplayName == "Computer A"));

        var srcPath = Path.Combine(_tempDir, "p2p-big.bin");
        var bytes = new byte[20 * 1024 * 1024 + 7];
        Random.Shared.NextBytes(bytes);
        await File.WriteAllBytesAsync(srcPath, bytes, ct);

        var sent = await filesA.SendFileAsync("Computer B", srcPath, cancellationToken: ct);
        Assert.Equal(Convert.ToHexStringLower(System.Security.Cryptography.SHA256.HashData(bytes)), sent.Sha256);
        Assert.Equal(bytes, await File.ReadAllBytesAsync(sent.SavedPath, ct));
    }

    [Fact]
    public async Task ArtifactStoreEnforces72HourRetentionAndSanitizesFileNames()
    {
        var store = new ArtifactStore(Path.Combine(_tempDir, "retention"));
        var src = Path.Combine(_tempDir, "sample.txt");
        await File.WriteAllTextAsync(src, "hello artifact", TestContext.Current.CancellationToken);

        var meta = await store.PutFileAsync(src, @"..\..\evil\sample.txt", TestContext.Current.CancellationToken);
        Assert.Equal("sample.txt", meta.FileName);
        Assert.True(store.TryGet(meta.ArtifactId, out _, out _, now: meta.CreatedUtc.AddHours(71)));
        Assert.Equal(0, store.PruneExpired(meta.CreatedUtc.AddHours(71)));

        // Past 72 hours -> pruned automatically.
        Assert.Equal(1, store.PruneExpired(meta.CreatedUtc.AddHours(73)));
        Assert.False(store.TryGet(meta.ArtifactId, out _, out _, now: meta.CreatedUtc.AddHours(73)));
    }

    [Fact]
    public void DiskSpaceRejectsRequestsLargerThanFreeSpace()
    {
        DiskSpace.EnsureFree(_tempDir, 1);
        var ex = Assert.Throws<IOException>(() => DiskSpace.EnsureFree(_tempDir, long.MaxValue));
        Assert.StartsWith("Not enough disk space", ex.Message);
    }

    [Fact]
    public void MeshToolsResolvesPeerNamesFlexiblyAndRejectsSelfOrAmbiguous()
    {
        IReadOnlyList<string> peers = ["Computer A", "Computer B", "Workstation (192.168.1.10)", "Workstation (192.168.1.11)"];

        Assert.Equal("Computer B", MeshTools.ResolvePeerName("computerb", peers, "Computer A"));
        Assert.Equal("Computer B", MeshTools.ResolvePeerName("@Computer B", peers, "Computer A"));
        Assert.Throws<ArgumentException>(() => MeshTools.ResolvePeerName("Computer A", peers, "Computer A"));
        Assert.Throws<ArgumentException>(() => MeshTools.ResolvePeerName("Workstation", peers, "Computer A"));
        Assert.Throws<InvalidOperationException>(() => MeshTools.ResolvePeerName("GhostPC", peers, "Computer A"));
    }

    [Fact]
    public async Task HubKeepsJoinedNodesInJsonFileAfterDisconnectReconnectAndRestart()
    {
        var path = Path.Combine(_tempDir, "hub", "known-nodes.json");
        await using (var hub = await TestHubServer.StartAsync(new KnownNodeList(path)))
        {
            await using var clientB = new HubMeshNode(hub.WebSocketUri,
                                                     "Computer B",
                                                     null,
                                                     (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
            clientB.Start();
            await WaitUntilAsync(() => clientB.State == MeshConnectionState.Connected);

            var clientA = new HubMeshNode(hub.WebSocketUri,
                                         "Computer A",
                                         null,
                                         (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
            clientA.Start();
            await WaitUntilAsync(() => clientB.OnlinePeers.Contains("Computer A"));
            await clientA.DisposeAsync();
            await WaitUntilAsync(() => !clientB.OnlinePeers.Contains("Computer A"));

            Assert.Equal(["Computer A", "Computer B"], clientB.KnownPeers);
            Assert.Equal(["Computer A", "Computer B"], new KnownNodeList(path).Names);

            // Reconnecting restores Computer A to OnlinePeers without duplicating KnownPeers.
            await using var clientAReconnect = new HubMeshNode(hub.WebSocketUri,
                                                              "Computer A",
                                                              null,
                                                              (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
            clientAReconnect.Start();
            await WaitUntilAsync(() => clientB.OnlinePeers.Contains("Computer A"));
            Assert.Equal(["Computer A", "Computer B"], clientB.KnownPeers);
        }

        // After Hub restarts, a new client still receives previously joined offline nodes.
        await using var restartedHub = await TestHubServer.StartAsync(new KnownNodeList(path));
        await using var clientC = new HubMeshNode(restartedHub.WebSocketUri,
                                                 "Computer C",
                                                 null,
                                                 (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)));
        clientC.Start();
        await WaitUntilAsync(() => clientC.State == MeshConnectionState.Connected);

        Assert.Equal(["Computer C"], clientC.OnlinePeers);
        Assert.Equal(["Computer A", "Computer B", "Computer C"], clientC.KnownPeers);
    }

    [Fact]
    public async Task PeerToPeerKeepsJoinedPeersInJsonFileAfterDisconnectAndRestart()
    {
        var port = NextTestPort();
        var options = new PeerMeshOptions
        {
            DiscoveryPort = port,
            BeaconInterval = TimeSpan.FromMilliseconds(200),
            PeerTimeout = TimeSpan.FromSeconds(4),
            LoopbackOnly = true,
        };
        var pathA = Path.Combine(_tempDir, "p2p-a", "known-peers.json");
        var pathB = Path.Combine(_tempDir, "p2p-b", "known-peers.json");

        await using (var nodeA = new PeerMeshNode("Computer A",
                                                  "known-p2p-key",
                                                  (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                  options,
                                                  knownPeers: new KnownNodeList(pathA)))
        {
            var nodeB = new PeerMeshNode("Computer B",
                                         "known-p2p-key",
                                         (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                         options,
                                         knownPeers: new KnownNodeList(pathB));
            nodeA.Start();
            nodeB.Start();

            await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B") && nodeB.OnlinePeers.Contains("Computer A"));
            await nodeB.DisposeAsync();
            await WaitUntilAsync(() => !nodeA.OnlinePeers.Contains("Computer B"));

            Assert.Equal(["Computer B"], nodeA.KnownPeers);
            Assert.Equal(["Computer B"], new KnownNodeList(pathA).Names);
            Assert.Equal(["Computer A"], new KnownNodeList(pathB).Names);

            // Rejoining restores Computer B to OnlinePeers without duplicating KnownPeers.
            await using var nodeBReconnect = new PeerMeshNode("Computer B",
                                                              "known-p2p-key",
                                                              (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                              options,
                                                              knownPeers: new KnownNodeList(pathB));
            nodeBReconnect.Start();
            await WaitUntilAsync(() => nodeA.OnlinePeers.Contains("Computer B"));
            Assert.Equal(["Computer B"], nodeA.KnownPeers);
        }

        // Restarting Computer A alone reloads Computer B from known-peers.json.
        await using var nodeARestart = new PeerMeshNode("Computer A",
                                                        "known-p2p-key",
                                                        (_, _) => Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0)),
                                                        options,
                                                        knownPeers: new KnownNodeList(pathA));
        nodeARestart.Start();
        Assert.Equal(["Computer B"], nodeARestart.KnownPeers);
        Assert.DoesNotContain("Computer B", nodeARestart.OnlinePeers);
    }

    [Fact]
    public async Task PeerToPeerWaitsForDiscoveryAndNotifiesWhenAnOfflinePeerExpires()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        var knownPeers = new KnownNodeList(path, timeProvider: clock);
        knownPeers.Add(["Offline", "Online"]);
        clock.Now += TimeSpan.FromDays(11);

        var options = new PeerMeshOptions
        {
            DiscoveryPort = NextTestPort(),
            BeaconInterval = TimeSpan.FromMilliseconds(200),
            PeerTimeout = TimeSpan.FromSeconds(4),
            LoopbackOnly = true,
        };
        await using var online = new PeerMeshNode("Online", "known-peer-key", AnswerTask, options);
        await using var observer = new PeerMeshNode("Observer",
                                                    "known-peer-key",
                                                    AnswerTask,
                                                    options,
                                                    knownPeers: knownPeers);
        var pruned = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        observer.PeersChanged += peers =>
        {
            if (peers.Contains("Online") && !observer.KnownPeers.Contains("Offline"))
            {
                pruned.TrySetResult();
            }
        };

        online.Start();
        observer.Start();
        Assert.Contains("Offline", observer.KnownPeers);
        await pruned.Task.WaitAsync(TimeSpan.FromSeconds(8), TestContext.Current.CancellationToken);

        Assert.Equal(["Online"], observer.KnownPeers);
        var reloaded = new KnownNodeList(path, timeProvider: clock);
        Assert.Equal(["Online"], reloaded.Names);
        Assert.Equal(["Offline"], reloaded.ExpiredNames);
    }

    [Fact]
    public void KnownNodeListIgnoresDuplicatesClearsAndHandlesCorruptOrLockedFiles()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var errors = new List<string>();
        var list = new KnownNodeList(path, errors.Add);

        Assert.True(list.Add(["Computer B", "Computer A"]));
        Assert.False(list.Add(["computer a", " "]));
        Assert.Equal(["Computer A", "Computer B"], new KnownNodeList(path).Names);

        // A transient file lock on load must not overwrite existing saved nodes, and a later add merges and saves.
        KnownNodeList lockedList;
        using (new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None))
        {
            lockedList = new KnownNodeList(path, errors.Add, TimeSpan.Zero);
            Assert.NotEmpty(errors);
            Assert.True(lockedList.Add(["Computer C"]));
            Assert.Equal(["Computer C"], lockedList.Names);
        }

        // File was untouched while locked; next add merges previously saved nodes with Computer C.
        Assert.Equal(["Computer A", "Computer B"], new KnownNodeList(path).Names);
        Assert.False(lockedList.Add(["Computer C"]));
        Assert.Equal(["Computer A", "Computer B", "Computer C"], lockedList.Names);
        Assert.Equal(["Computer A", "Computer B", "Computer C"], new KnownNodeList(path).Names);

        // Retry save after transient lock during Add.
        var retryList = new KnownNodeList(path, retryInterval: TimeSpan.Zero);
        using (new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None))
        {
            Assert.True(retryList.Add(["Computer D"]));
            Assert.Equal(["Computer A", "Computer B", "Computer C", "Computer D"], retryList.Names);
        }

        Assert.False(retryList.Add(["Computer D"]));
        Assert.Equal(["Computer A", "Computer B", "Computer C", "Computer D"], new KnownNodeList(path).Names);

        retryList.Clear();
        Assert.Empty(retryList.Names);
        Assert.Empty(new KnownNodeList(path).Names);

        // With the default interval, a call that adds no name does not retry a failed save at once.
        var throttledErrors = new List<string>();
        var throttledList = new KnownNodeList(path, throttledErrors.Add);
        using (new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None))
        {
            Assert.True(throttledList.Add(["Computer E"]));
            var count = throttledErrors.Count;
            Assert.False(throttledList.Add(["Computer E"]));
            Assert.Equal(count, throttledErrors.Count);
        }

        File.WriteAllText(path, "not json");
        Assert.Empty(new KnownNodeList(path, errors.Add).Names);
    }

    [Fact]
    public void KnownNodeListPrunesOnlyAfterTenDaysAndPersistsOnlineLastSeen()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        var maxAge = TimeSpan.FromDays(10);
        var list = new KnownNodeList(path, timeProvider: clock);
        list.Add(["Offline", "Online"]);

        clock.Now += maxAge;
        Assert.False(list.Prune(maxAge, ["online"]));
        Assert.Equal(["Offline", "Online"], list.Names);
        Assert.Empty(list.ExpiredNames);

        clock.Now += TimeSpan.FromHours(1);
        var reloaded = new KnownNodeList(path, timeProvider: clock);
        Assert.True(reloaded.Prune(maxAge, []));
        Assert.Equal(["Online"], reloaded.Names);
        Assert.Equal(["Offline"], reloaded.ExpiredNames);

        var persisted = new KnownNodeList(path, timeProvider: clock);
        Assert.Equal(["Online"], persisted.Names);
        Assert.Equal(["Offline"], persisted.ExpiredNames);

        persisted.Touch(["Offline"]);
        Assert.Equal(["Offline"], persisted.ExpiredNames);
        Assert.True(persisted.Add(["offline"]));
        Assert.Empty(new KnownNodeList(path, timeProvider: clock).ExpiredNames);
    }

    [Fact]
    public void KnownNodeListRecoversAndClearsPersistedExpiryRecords()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        var list = new KnownNodeList(path, timeProvider: clock);
        list.Add(["Old peer"]);
        clock.Now += TimeSpan.FromDays(11);
        Assert.True(list.Prune(TimeSpan.FromDays(10), []));
        Assert.Equal(["Old peer"], list.ExpiredNames);

        KnownNodeList reloaded;
        using (new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.None))
        {
            reloaded = new KnownNodeList(path, timeProvider: clock);
            Assert.Empty(reloaded.ExpiredNames);
        }

        Assert.True(reloaded.Prune(TimeSpan.FromDays(10), []));
        Assert.Equal(["Old peer"], reloaded.ExpiredNames);
        reloaded.Clear();

        Assert.Empty(reloaded.ExpiredNames);
        Assert.Empty(new KnownNodeList(path, timeProvider: clock).ExpiredNames);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public void KnownNodeListRefreshDoesNotRestoreClearedPeers(bool prune)
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var list = new KnownNodeList(path);
        list.Add(["Old peer"]);
        list.Clear();

        if (prune)
        {
            list.Prune(TimeSpan.FromDays(10), ["Old peer"]);
        }
        else
        {
            list.Touch(["Old peer"]);
        }

        Assert.Empty(list.Names);
        Assert.Empty(new KnownNodeList(path).Names);
    }

    [Fact]
    public void KnownNodeListPurgesExpiryRecordsEightHoursAfterPruning()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        var maxAge = TimeSpan.FromDays(10);
        var list = new KnownNodeList(path, timeProvider: clock);
        list.Add(["Old peer"]);
        clock.Now += TimeSpan.FromDays(12);
        Assert.True(list.Prune(maxAge, []));

        clock.Now += TimeSpan.FromHours(4);
        var reloaded = new KnownNodeList(path, timeProvider: clock);
        Assert.Equal(["Old peer"], reloaded.ExpiredNames);
        clock.Now += TimeSpan.FromHours(4);
        Assert.False(reloaded.Prune(maxAge, []));
        Assert.Equal(["Old peer"], reloaded.ExpiredNames);

        clock.Now += TimeSpan.FromMinutes(1);
        Assert.Empty(reloaded.ExpiredNames);
        Assert.Contains("Old peer", File.ReadAllText(path));
        Assert.True(reloaded.Prune(maxAge, []));
        Assert.DoesNotContain("Old peer", File.ReadAllText(path));
        Assert.False(reloaded.Prune(maxAge, []));
    }

    [Fact]
    public void KnownNodeListMigratesUntimedExpiryRecordsOnce()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        File.WriteAllText(path, """{"nodes":[],"expiredNames":["Old peer"]}""");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        Assert.Equal(["Old peer"], new KnownNodeList(path, timeProvider: clock).ExpiredNames);

        clock.Now += TimeSpan.FromHours(7);
        var reloaded = new KnownNodeList(path, timeProvider: clock);
        Assert.Equal(["Old peer"], reloaded.ExpiredNames);

        clock.Now += TimeSpan.FromHours(2);
        Assert.True(reloaded.Prune(TimeSpan.FromDays(10), []));
        Assert.DoesNotContain("Old peer", File.ReadAllText(path));
    }

    [Fact]
    public void KnownNodeListMigratesLegacyNamesWithAFullRetentionWindow()
    {
        var path = Path.Combine(_tempDir, "known-peers.json");
        File.WriteAllText(path, """{"nodes":["Computer A","Computer B"]}""");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);

        Assert.Equal(["Computer A", "Computer B"], new KnownNodeList(path, timeProvider: clock).Names);
        using var migrated = JsonDocument.Parse(File.ReadAllText(path));
        var entry = migrated.RootElement.GetProperty("nodes")[0];
        Assert.Equal("Computer A", entry.GetProperty("name").GetString());
        Assert.Equal(clock.Now, entry.GetProperty("lastSeenUtc").GetDateTimeOffset());

        clock.Now += TimeSpan.FromDays(10) + TimeSpan.FromHours(1);
        var reloaded = new KnownNodeList(path, timeProvider: clock);
        Assert.True(reloaded.Prune(TimeSpan.FromDays(10), []));
        Assert.Empty(reloaded.Names);
    }

    [Fact]
    public async Task HubBroadcastsKnownNodesWithoutPeersOfflineForMoreThanTenDays()
    {
        var path = Path.Combine(_tempDir, "known-nodes.json");
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        await using var hub = await TestHubServer.StartAsync(new KnownNodeList(path, timeProvider: clock));
        await using var online = new HubMeshNode(hub.WebSocketUri, "Online", null, AnswerTask);

        await using (var offline = new HubMeshNode(hub.WebSocketUri, "Offline", null, AnswerTask))
        {
            online.Start();
            offline.Start();
            await WaitUntilAsync(() => online.OnlinePeers.Contains("Offline"));
            clock.Now += TimeSpan.FromDays(1);
        }

        await WaitUntilAsync(() => !online.OnlinePeers.Contains("Offline"));
        Assert.Equal(["Offline", "Online"], online.KnownPeers);

        clock.Now += TimeSpan.FromDays(10);
        await hub.Router.PruneKnownNodesAsync(TestContext.Current.CancellationToken);
        Assert.Equal(["Offline", "Online"], hub.Router.KnownNodes);
        Assert.Empty(online.ExpiredPeers);

        clock.Now += TimeSpan.FromHours(1);
        await hub.Router.PruneKnownNodesAsync(TestContext.Current.CancellationToken);
        await WaitUntilAsync(() => online.ExpiredPeers.SequenceEqual(["Offline"]));
        Assert.Equal(["Online"], online.KnownPeers);
        Assert.Equal(["Online"], new KnownNodeList(path, timeProvider: clock).Names);

        await using (var newcomer = new HubMeshNode(hub.WebSocketUri, "Newcomer", null, AnswerTask))
        {
            newcomer.Start();
            await WaitUntilAsync(() => newcomer.State == MeshConnectionState.Connected);
            Assert.Equal(["Offline"], newcomer.ExpiredPeers);
        }

        await WaitUntilAsync(() => !online.OnlinePeers.Contains("Newcomer"));
        await using var rejoined = new HubMeshNode(hub.WebSocketUri, "Offline", null, AnswerTask);
        rejoined.Start();
        await WaitUntilAsync(() => online.OnlinePeers.Contains("Offline") && online.ExpiredPeers.Count == 0);
        Assert.Equal(["Newcomer", "Offline", "Online"], online.KnownPeers);
    }

    [Fact]
    public async Task HubOmitsAgedExpiryRecordsFromPresenceMessagesBeforeCleanup()
    {
        var clock = new ManualTimeProvider(DateTimeOffset.UnixEpoch);
        var knownNodes = new KnownNodeList(timeProvider: clock);
        knownNodes.Add(["Old peer"]);
        clock.Now += TimeSpan.FromDays(11);
        Assert.True(knownNodes.Prune(TimeSpan.FromDays(10), []));
        await using var hub = await TestHubServer.StartAsync(knownNodes);
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(TestContext.Current.CancellationToken);
        deadline.CancelAfter(TimeSpan.FromSeconds(20));
        var ct = deadline.Token;

        async Task<RegisteredPayload> RegisterAsync(WebSocketJsonChannel channel, string name)
        {
            await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.Register, new RegisterPayload(name)), ct);
            var response = await channel.ReceiveAsync(ct);
            Assert.NotNull(response);
            Assert.Equal(MeshMessageTypes.Registered, response.Type);

            return Assert.IsType<RegisteredPayload>(response.DeserializePayload<RegisteredPayload>());
        }

        using var observerSocket = new ClientWebSocket();
        observerSocket.Options.Proxy = null;
        await observerSocket.ConnectAsync(hub.WebSocketUri, ct);
        using var observer = new WebSocketJsonChannel(observerSocket);
        var firstRegistration = await RegisterAsync(observer, "Observer");
        Assert.Equal(["Old peer"], firstRegistration.ExpiredNodes);

        clock.Now += TimeSpan.FromHours(8) + TimeSpan.FromMinutes(1);
        using var newcomerSocket = new ClientWebSocket();
        newcomerSocket.Options.Proxy = null;
        await newcomerSocket.ConnectAsync(hub.WebSocketUri, ct);
        using var newcomer = new WebSocketJsonChannel(newcomerSocket);
        var secondRegistration = await RegisterAsync(newcomer, "Newcomer");
        Assert.NotNull(secondRegistration.ExpiredNodes);
        Assert.Empty(secondRegistration.ExpiredNodes);

        var response = await observer.ReceiveAsync(ct);
        Assert.NotNull(response);
        Assert.Equal(MeshMessageTypes.PeersUpdated, response.Type);
        var update = Assert.IsType<PeersUpdatedPayload>(response.DeserializePayload<PeersUpdatedPayload>());
        Assert.Contains("Newcomer", update.Peers);
        Assert.NotNull(update.ExpiredNodes);
        Assert.Empty(update.ExpiredNodes);
    }

    private static Task<RemoteTaskResult> AnswerTask(IncomingRemoteTask task, CancellationToken cancellationToken) =>
        Task.FromResult(new RemoteTaskResult(RemoteRunStatus.Answered, "", 0));

    private static int NextTestPort()
    {
        using var udp = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        return ((IPEndPoint)udp.Client.LocalEndPoint!).Port;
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

    public void Dispose()
    {
        if (Directory.Exists(_tempDir))
        {
            Directory.Delete(_tempDir, recursive: true);
        }
    }

    private sealed class TestHubServer(WebApplication app, Uri webSocketUri) : IAsyncDisposable
    {
        public Uri WebSocketUri { get; } = webSocketUri;

        public MeshHubRouter Router => app.Services.GetRequiredService<MeshHubRouter>();

        public static async Task<TestHubServer> StartAsync(KnownNodeList? knownNodes = null)
        {
            var builder = WebApplication.CreateBuilder();
            builder.Logging.ClearProviders();
            builder.WebHost.ConfigureKestrel(options => options.Listen(IPAddress.Loopback, 0));

            if (knownNodes is not null)
            {
                builder.Services.AddSingleton(knownNodes);
            }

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

                using var socket = await context.WebSockets.AcceptWebSocketAsync();
                await router.HandleConnectionAsync(socket, context.RequestAborted);
            });

            await app.StartAsync();
            var addresses = app.Services.GetRequiredService<IServer>().Features.Get<IServerAddressesFeature>()!;
            var httpUri = new Uri(addresses.Addresses.First());
            return new TestHubServer(app, new Uri($"ws://127.0.0.1:{httpUri.Port}/ws"));
        }

        public async ValueTask DisposeAsync()
        {
            await app.StopAsync();
            await app.DisposeAsync();
        }
    }
}
