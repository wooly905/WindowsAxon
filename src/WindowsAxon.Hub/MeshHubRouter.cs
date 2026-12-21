using System.Collections.Concurrent;
using System.Net.WebSockets;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.Hub;

/// <summary>
/// Routes registration, peer presence, legacy tasks, generic RPCs, binary streams, and broadcasts.
/// It also stores node logs.
/// </summary>
public sealed class MeshHubRouter(KnownNodeList? knownNodes = null, HubLogStore? logStore = null)
{
    private const int MaxLanesPerNode = 8;

    private readonly KnownNodeList _knownNodes = knownNodes ?? new KnownNodeList();
    private readonly ConcurrentDictionary<string, ConnectedNode> _nodes = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, ActiveTask> _tasks = new();
    private readonly ConcurrentDictionary<string, ActiveRoute> _rpcs = new();
    private readonly ConcurrentDictionary<string, ActiveStreamRoute> _streams = new();

    // Orders peer-list messages: a new node gets Registered before any PeersUpdated, and snapshots go out in order.
    private readonly SemaphoreSlim _membership = new(1, 1);

    public IReadOnlyList<string> OnlineNodes =>
        [.. _nodes.Values.Select(n => n.Name).Order(StringComparer.OrdinalIgnoreCase)];

    public IReadOnlyList<PeerInfo> OnlinePeerInfos =>
        [.. _nodes.Values
            .OrderBy(n => n.Name, StringComparer.OrdinalIgnoreCase)
            .Select(n => new PeerInfo(n.NodeId, n.Name, n.Capabilities, n.ConnectedUtc))];

    // Messages being routed. A final reply removes its route before it is sent, so the route maps alone are not enough.
    private int _messagesInFlight;

    /// <summary>True when no message, task, RPC, or binary stream is being relayed.</summary>
    public bool IsIdle => Volatile.Read(ref _messagesInFlight) == 0
        && _tasks.IsEmpty && _rpcs.IsEmpty && _streams.IsEmpty;

    /// <summary>Nodes that are online or within the offline retention window.</summary>
    public IReadOnlyList<string> KnownNodes => _knownNodes.Names;

    internal async Task PruneKnownNodesAsync(CancellationToken cancellationToken)
    {
        await _membership.WaitAsync(cancellationToken);

        try
        {
            if (_knownNodes.Prune(KnownNodeList.Retention, OnlineNodes))
            {
                await SendPeerSnapshotAsync(excludeNode: null, cancellationToken);
            }
        }
        finally
        {
            _membership.Release();
        }
    }

    private IReadOnlyList<string> HubFeatures => logStore is null
        ? [MeshHubFeatures.StreamLanes]
        : [MeshHubFeatures.StreamLanes, MeshHubFeatures.CentralLogs];

    public async Task HandleConnectionAsync(WebSocket socket, CancellationToken cancellationToken)
    {
        using var channel = new WebSocketJsonChannel(socket);
        string? registeredName = null;
        try
        {
            var first = await channel.ReceiveAsync(cancellationToken);

            if (first?.Type == MeshMessageTypes.LaneAttach
                && first.DeserializePayload<LaneAttachPayload>() is { } attach)
            {
                await HandleLaneAsync(channel, attach, cancellationToken);

                return;
            }

            if (first is null || first.Type != MeshMessageTypes.Register
                || first.DeserializePayload<RegisterPayload>() is not { } register
                || string.IsNullOrWhiteSpace(register.NodeName))
            {
                await TrySendAsync(channel,
                                   MeshEnvelope.Create(MeshMessageTypes.Error,
                                                       new ErrorPayload("invalid_register", "First message must be a valid register payload.")),
                                   cancellationToken);
                await channel.CloseAsync(WebSocketCloseStatus.PolicyViolation, "Invalid registration", cancellationToken);
                return;
            }

            var nodeName = register.NodeName.Trim();
            var nodeId = string.IsNullOrWhiteSpace(register.NodeId) ? $"legacy-{Guid.NewGuid():N}" : register.NodeId.Trim();
            var capabilities = register.Capabilities ?? PeerCapabilities.Default;
            var node = new ConnectedNode(nodeName, nodeId, capabilities, DateTimeOffset.UtcNow, channel);
            bool added;
            await _membership.WaitAsync(cancellationToken);
            try
            {
                added = _nodes.TryAdd(nodeName, node);
                if (added)
                {
                    registeredName = nodeName;
                    _knownNodes.RecordPresence(nodeName);
                    await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.Registered,
                                                                new RegisteredPayload(nodeName,
                                                                                      OnlineNodes,
                                                                                      OnlinePeerInfos,
                                                                                      KnownNodes,
                                                                                      HubFeatures,
                                                                                      _knownNodes.ExpiredNames)),
                                            cancellationToken);
                }
            }
            finally
            {
                _membership.Release();
            }

            if (!added)
            {
                await TrySendAsync(channel,
                                   MeshEnvelope.Create(MeshMessageTypes.Error,
                                                       new ErrorPayload("duplicate_node", $"Node name '{nodeName}' is already connected.")),
                                   cancellationToken);
                await channel.CloseAsync(WebSocketCloseStatus.PolicyViolation, "Duplicate node name", cancellationToken);
                return;
            }

            await BroadcastPeersAsync(excludeNode: nodeName, cancellationToken);

            while (!cancellationToken.IsCancellationRequested)
            {
                var frame = await channel.ReceiveFrameAsync(cancellationToken);

                if (frame is null)
                {
                    break;
                }

                Interlocked.Increment(ref _messagesInFlight);
                try
                {
                    if (frame.Binary is { } binary)
                    {
                        await RouteBinaryAsync(node, 0, binary, cancellationToken);
                    }
                    else
                    {
                        await RouteMessageAsync(node, frame.Envelope!, cancellationToken);
                    }
                }
                finally
                {
                    Interlocked.Decrement(ref _messagesInFlight);
                }
            }
        }
        catch (OperationCanceledException)
        {
        }
        catch (WebSocketException)
        {
        }
        finally
        {
            if (registeredName is not null)
            {
                ConnectedNode? removed;
                await _membership.WaitAsync();
                try
                {
                    if (_nodes.TryRemove(registeredName, out removed))
                    {
                        _knownNodes.Touch([registeredName]);
                    }
                }
                finally
                {
                    _membership.Release();
                }

                if (removed is not null)
                {
                    foreach (var lane in removed.Lanes.Values)
                    {
                        await StopLaneAsync(lane);
                    }
                }

                await CleanupForDisconnectedNodeAsync(registeredName);
                await BroadcastPeersAsync(excludeNode: null, CancellationToken.None);
            }
        }
    }

    private async Task RouteMessageAsync(ConnectedNode sender, MeshEnvelope envelope, CancellationToken cancellationToken)
    {
        switch (envelope.Type)
        {
            case MeshMessageTypes.TaskDispatch:
                if (envelope.DeserializePayload<TaskDispatchPayload>() is { } dispatch)
                {
                    await HandleDispatchAsync(sender, dispatch, cancellationToken);
                }
                break;

            case MeshMessageTypes.TaskToolStarted:
                if (envelope.DeserializePayload<TaskToolStartedPayload>() is { } started
                    && _tasks.TryGetValue(started.TaskId, out var taskForTool)
                    && string.Equals(taskForTool.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(taskForTool.CallerNode, out var callerForTool))
                {
                    await TrySendAsync(callerForTool.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.TaskApprovalRequest:
                if (envelope.DeserializePayload<TaskApprovalRequestPayload>() is { } req
                    && _tasks.TryGetValue(req.TaskId, out var taskForApproval)
                    && string.Equals(taskForApproval.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(taskForApproval.CallerNode, out var callerForApproval))
                {
                    await TrySendAsync(callerForApproval.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.TaskApprovalResponse:
                if (envelope.DeserializePayload<TaskApprovalResponsePayload>() is { } resp
                    && _tasks.TryGetValue(resp.TaskId, out var taskForResp)
                    && string.Equals(taskForResp.CallerNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(taskForResp.TargetNode, out var targetForResp))
                {
                    await TrySendAsync(targetForResp.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.TaskCancel:
                if (envelope.DeserializePayload<TaskCancelPayload>() is { } cancel
                    && _tasks.TryGetValue(cancel.TaskId, out var taskForCancel)
                    && string.Equals(taskForCancel.CallerNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(taskForCancel.TargetNode, out var targetForCancel))
                {
                    await TrySendAsync(targetForCancel.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.TaskComplete:
                if (envelope.DeserializePayload<TaskCompletePayload>() is { } complete
                    && _tasks.TryRemove(complete.TaskId, out var taskForDone)
                    && string.Equals(taskForDone.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(taskForDone.CallerNode, out var callerForDone))
                {
                    await TrySendAsync(callerForDone.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.RpcRequest:
                if (envelope.DeserializePayload<RpcRequestPayload>() is { } rpcReq)
                {
                    await HandleRpcRequestAsync(sender, rpcReq, cancellationToken);
                }
                break;

            case MeshMessageTypes.RpcEvent:
                if (envelope.DeserializePayload<RpcEventPayload>() is { } rpcEvent
                    && _rpcs.TryGetValue(rpcEvent.CorrelationId, out var rpcForEvent)
                    && string.Equals(rpcForEvent.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(rpcForEvent.CallerNode, out var callerForRpcEvent))
                {
                    await TrySendAsync(callerForRpcEvent.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.RpcCancel:
                if (envelope.DeserializePayload<RpcCancelPayload>() is { } rpcCancel
                    && _rpcs.TryGetValue(rpcCancel.CorrelationId, out var rpcForCancel)
                    && string.Equals(rpcForCancel.CallerNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(rpcForCancel.TargetNode, out var targetForRpcCancel))
                {
                    await TrySendAsync(targetForRpcCancel.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.RpcResponse:
                if (envelope.DeserializePayload<RpcResponsePayload>() is { } rpcResp
                    && _rpcs.TryRemove(rpcResp.CorrelationId, out var rpcForResp)
                    && string.Equals(rpcForResp.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase)
                    && _nodes.TryGetValue(rpcForResp.CallerNode, out var callerForRpcResp))
                {
                    await TrySendAsync(callerForRpcResp.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.StreamOpen:
                if (envelope.DeserializePayload<StreamOpenPayload>() is { } streamOpen)
                {
                    await HandleStreamOpenAsync(sender, streamOpen, cancellationToken);
                }
                break;

            case MeshMessageTypes.StreamAccept:
                if (envelope.DeserializePayload<StreamAcceptPayload>() is { } streamAccept
                    && _streams.TryGetValue(streamAccept.StreamId, out var streamForAccept)
                    && string.Equals(streamForAccept.TargetNode, sender.Name, StringComparison.OrdinalIgnoreCase))
                {
                    if (!streamAccept.Accepted)
                    {
                        _streams.TryRemove(streamAccept.StreamId, out _);
                    }

                    if (_nodes.TryGetValue(streamForAccept.CallerNode, out var callerForAccept))
                    {
                        await TrySendAsync(callerForAccept.Channel, envelope, cancellationToken);
                    }
                }
                break;

            case MeshMessageTypes.StreamChunk:
                if (envelope.DeserializePayload<StreamChunkPayload>() is { } streamChunk
                    && _streams.TryGetValue(streamChunk.StreamId, out var streamForChunk)
                    && TryGetStreamPeer(streamForChunk, sender.Name, out var peerForChunk))
                {
                    await TrySendAsync(peerForChunk.Channel, envelope, cancellationToken);
                }
                break;

            case MeshMessageTypes.StreamClose:
                await RouteStreamCloseAsync(sender, envelope, cancellationToken);
                break;

            case MeshMessageTypes.Broadcast:
                if (envelope.DeserializePayload<BroadcastPayload>() is { } broadcast)
                {
                    await HandleBroadcastAsync(sender, broadcast, cancellationToken);
                }
                break;

            case MeshMessageTypes.LogBatch:
                if (logStore is not null
                    && envelope.DeserializePayload<LogBatchPayload>() is
                    { StreamId.Length: > 0, Records: not null } logBatch)
                {
                    await HandleLogBatchAsync(sender, logBatch, cancellationToken);
                }
                break;
        }
    }

    private async Task HandleLogBatchAsync(ConnectedNode sender,
                                           LogBatchPayload batch,
                                           CancellationToken cancellationToken)
    {
        LogAckPayload ack;
        try
        {
            // Store under the authenticated sender name, not a name from the payload.
            ack = logStore!.Append(sender.Name, batch);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // No acknowledgement: the node keeps the records and sends them again.
            return;
        }

        await TrySendAsync(sender.Channel, MeshEnvelope.Create(MeshMessageTypes.LogAck, ack), cancellationToken);
    }

    private async Task HandleDispatchAsync(ConnectedNode caller, TaskDispatchPayload dispatch, CancellationToken cancellationToken)
    {
        if (!_nodes.TryGetValue(dispatch.TargetNode, out var target))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.TaskComplete,
                                                   new TaskCompletePayload(dispatch.TaskId,
                                                                           RemoteRunStatus.Failed,
                                                                           $"Peer '{dispatch.TargetNode}' is not online.",
                                                                           0)),
                               cancellationToken);
            return;
        }

        // Bind the task to the authenticated sender name rather than trusting the payload's CallerNode.
        var normalized = dispatch with { CallerNode = caller.Name, TargetNode = target.Name };
        var active = new ActiveTask(normalized.TaskId, caller.Name, target.Name);
        if (!_tasks.TryAdd(normalized.TaskId, active))
        {
            return;
        }

        var sent = await TrySendAsync(target.Channel,
                                      MeshEnvelope.Create(MeshMessageTypes.TaskDispatch, normalized),
                                      cancellationToken);
        if (!sent && _tasks.TryRemove(normalized.TaskId, out _))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.TaskComplete,
                                                   new TaskCompletePayload(normalized.TaskId,
                                                                           RemoteRunStatus.Failed,
                                                                           $"Peer '{target.Name}' disconnected before receiving the task.",
                                                                           0)),
                               cancellationToken);
        }
    }

    private async Task HandleRpcRequestAsync(ConnectedNode caller, RpcRequestPayload request, CancellationToken cancellationToken)
    {
        if (request.HopCount > MeshCallContext.DefaultMaxHops)
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.RpcResponse,
                                                   new RpcResponsePayload(request.CorrelationId,
                                                                          false,
                                                                          MeshEnvelope.EmptyObject,
                                                                          $"Mesh hop limit ({MeshCallContext.DefaultMaxHops}) exceeded.")),
                               cancellationToken);
            return;
        }

        if (!_nodes.TryGetValue(request.TargetNode, out var target))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.RpcResponse,
                                                   new RpcResponsePayload(request.CorrelationId,
                                                                          false,
                                                                          MeshEnvelope.EmptyObject,
                                                                          $"Peer '{request.TargetNode}' is not online.")),
                               cancellationToken);
            return;
        }

        var normalized = request with { CallerNode = caller.Name, TargetNode = target.Name };
        if (!_rpcs.TryAdd(normalized.CorrelationId, new ActiveRoute(caller.Name, target.Name)))
        {
            return;
        }

        var sent = await TrySendAsync(target.Channel,
                                      MeshEnvelope.Create(MeshMessageTypes.RpcRequest, normalized),
                                      cancellationToken);
        if (!sent && _rpcs.TryRemove(normalized.CorrelationId, out _))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.RpcResponse,
                                                   new RpcResponsePayload(normalized.CorrelationId,
                                                                          false,
                                                                          MeshEnvelope.EmptyObject,
                                                                          $"Peer '{target.Name}' disconnected before receiving the request.")),
                               cancellationToken);
        }
    }

    private async Task HandleStreamOpenAsync(ConnectedNode caller, StreamOpenPayload open, CancellationToken cancellationToken)
    {
        if (open.HopCount > MeshCallContext.DefaultMaxHops)
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.StreamAccept,
                                                   new StreamAcceptPayload(open.StreamId,
                                                                           false,
                                                                           MeshEnvelope.EmptyObject,
                                                                           $"Mesh hop limit ({MeshCallContext.DefaultMaxHops}) exceeded.")),
                               cancellationToken);
            return;
        }

        if (!_nodes.TryGetValue(open.TargetNode, out var target))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.StreamAccept,
                                                   new StreamAcceptPayload(open.StreamId,
                                                                           false,
                                                                           MeshEnvelope.EmptyObject,
                                                                           $"Peer '{open.TargetNode}' is not online.")),
                               cancellationToken);
            return;
        }

        var normalized = open with { CallerNode = caller.Name, TargetNode = target.Name };
        if (!_streams.TryAdd(normalized.StreamId, new ActiveStreamRoute(caller.Name, target.Name)))
        {
            return;
        }

        var sent = await TrySendAsync(target.Channel,
                                      MeshEnvelope.Create(MeshMessageTypes.StreamOpen, normalized),
                                      cancellationToken);
        if (!sent && _streams.TryRemove(normalized.StreamId, out _))
        {
            await TrySendAsync(caller.Channel,
                               MeshEnvelope.Create(MeshMessageTypes.StreamAccept,
                                                   new StreamAcceptPayload(normalized.StreamId,
                                                                           false,
                                                                           MeshEnvelope.EmptyObject,
                                                                           $"Peer '{target.Name}' disconnected before accepting the stream.")),
                               cancellationToken);
        }
    }

    private async Task HandleLaneAsync(WebSocketJsonChannel channel,
                                       LaneAttachPayload attach,
                                       CancellationToken cancellationToken)
    {
        if (attach.Lane is < 1 or > MaxLanesPerNode
            || string.IsNullOrWhiteSpace(attach.NodeName)
            || !_nodes.TryGetValue(attach.NodeName.Trim(), out var node)
            || !string.Equals(node.NodeId, attach.NodeId, StringComparison.Ordinal))
        {
            await TrySendAsync(channel,
                               MeshEnvelope.Create(MeshMessageTypes.Error,
                                                   new ErrorPayload("invalid_lane",
                                                                    "Lane must belong to a registered node.")),
                               cancellationToken);
            await channel.CloseAsync(WebSocketCloseStatus.PolicyViolation, "Invalid lane", cancellationToken);

            return;
        }

        using var stop = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        var lane = new LaneConnection(channel, stop);

        if (node.Lanes.TryGetValue(attach.Lane, out var previous))
        {
            await StopLaneAsync(previous);
        }

        node.Lanes[attach.Lane] = lane;
        try
        {
            await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.LaneAttached, MeshEnvelope.EmptyObject),
                                    stop.Token);

            while (!stop.IsCancellationRequested)
            {
                var frame = await channel.ReceiveFrameAsync(stop.Token);

                if (frame is null)
                {
                    break;
                }

                Interlocked.Increment(ref _messagesInFlight);
                try
                {
                    if (frame.Binary is { } binary)
                    {
                        await RouteBinaryAsync(node, attach.Lane, binary, stop.Token);
                    }
                    else if (frame.Envelope is { Type: MeshMessageTypes.StreamClose } envelope)
                    {
                        await RouteStreamCloseAsync(node, envelope, stop.Token);
                    }
                }
                finally
                {
                    Interlocked.Decrement(ref _messagesInFlight);
                }
            }
        }
        catch (OperationCanceledException)
        {
            // The node disconnected, a newer lane replaced this one, or the hub is stopping.
        }
        catch (WebSocketException)
        {
            // The lane dropped. Streams on it fail when the next forward to it fails.
        }
        finally
        {
            node.Lanes.TryRemove(KeyValuePair.Create(attach.Lane, lane));
        }
    }

    private async Task RouteBinaryAsync(ConnectedNode sender,
                                        int lane,
                                        byte[] frame,
                                        CancellationToken cancellationToken)
    {
        if (!StreamChunkFrame.TryReadStreamId(frame, out var streamId)
            || !_streams.TryGetValue(streamId, out var route)
            || !TryGetStreamPeer(route, sender.Name, out var peer))
        {
            return;
        }

        // Keep each direction of a stream on one connection so its chunks stay in order.
        var toTarget = string.Equals(route.CallerNode, sender.Name, StringComparison.OrdinalIgnoreCase);
        var candidate = peer.Lanes.TryGetValue(lane, out var peerLane) ? peerLane.Channel : peer.Channel;
        var forward = route.PinForward(toTarget, candidate);

        if (await TrySendBinaryAsync(forward, frame, cancellationToken) || !_streams.TryRemove(streamId, out _))
        {
            return;
        }

        var reason = $"Lost the connection to '{peer.Name}' during stream transfer.";
        var failure = MeshEnvelope.Create(MeshMessageTypes.StreamClose,
                                          new StreamClosePayload(streamId, false, MeshEnvelope.EmptyObject, reason));
        await TrySendAsync(sender.Channel, failure, cancellationToken);
        await TrySendAsync(peer.Channel, failure, cancellationToken);
    }

    private async Task RouteStreamCloseAsync(ConnectedNode sender,
                                             MeshEnvelope envelope,
                                             CancellationToken cancellationToken)
    {
        if (envelope.DeserializePayload<StreamClosePayload>() is not { } streamClose
            || !_streams.TryGetValue(streamClose.StreamId, out var route)
            || !TryGetStreamPeer(route, sender.Name, out var peer))
        {
            return;
        }

        var isCaller = string.Equals(route.CallerNode, sender.Name, StringComparison.OrdinalIgnoreCase);

        if (!streamClose.Success || route.MarkClosed(isCaller))
        {
            _streams.TryRemove(streamClose.StreamId, out _);
        }

        // Send the close after the chunks, on the connection that carried them.
        await TrySendAsync(route.PinnedForward(isCaller) ?? peer.Channel, envelope, cancellationToken);
    }

    private async Task HandleBroadcastAsync(ConnectedNode sender, BroadcastPayload broadcast, CancellationToken cancellationToken)
    {
        if (broadcast.HopCount > MeshCallContext.DefaultMaxHops)
        {
            return;
        }

        var normalized = broadcast with { CallerNode = sender.Name };
        var envelope = MeshEnvelope.Create(MeshMessageTypes.Broadcast, normalized);
        var recipients = _nodes.Values
            .Where(n => !string.Equals(n.Name, sender.Name, StringComparison.OrdinalIgnoreCase))
            .ToList();
        await Task.WhenAll(recipients.Select(n => TrySendAsync(n.Channel, envelope, cancellationToken)));
    }

    private bool TryGetStreamPeer(ActiveStreamRoute route, string senderName, out ConnectedNode peer)
    {
        string peerName;
        if (string.Equals(route.CallerNode, senderName, StringComparison.OrdinalIgnoreCase))
        {
            peerName = route.TargetNode;
        }
        else if (string.Equals(route.TargetNode, senderName, StringComparison.OrdinalIgnoreCase))
        {
            peerName = route.CallerNode;
        }
        else
        {
            peer = null!;
            return false;
        }

        return _nodes.TryGetValue(peerName, out peer!);
    }

    private async Task CleanupForDisconnectedNodeAsync(string nodeName)
    {
        foreach (var (taskId, task) in _tasks)
        {
            if (string.Equals(task.TargetNode, nodeName, StringComparison.OrdinalIgnoreCase))
            {
                if (_tasks.TryRemove(taskId, out _) && _nodes.TryGetValue(task.CallerNode, out var caller))
                {
                    await TrySendAsync(caller.Channel,
                                       MeshEnvelope.Create(MeshMessageTypes.TaskComplete,
                                                           new TaskCompletePayload(taskId,
                                                                                   RemoteRunStatus.Failed,
                                                                                   $"Peer '{nodeName}' disconnected while running the request.",
                                                                                   0)),
                                       CancellationToken.None);
                }
            }
            else if (string.Equals(task.CallerNode, nodeName, StringComparison.OrdinalIgnoreCase))
            {
                if (_tasks.TryRemove(taskId, out _) && _nodes.TryGetValue(task.TargetNode, out var target))
                {
                    await TrySendAsync(target.Channel,
                                       MeshEnvelope.Create(MeshMessageTypes.TaskCancel, new TaskCancelPayload(taskId)),
                                       CancellationToken.None);
                }
            }
        }

        foreach (var (corrId, route) in _rpcs)
        {
            if (string.Equals(route.TargetNode, nodeName, StringComparison.OrdinalIgnoreCase))
            {
                if (_rpcs.TryRemove(corrId, out _) && _nodes.TryGetValue(route.CallerNode, out var caller))
                {
                    await TrySendAsync(caller.Channel,
                                       MeshEnvelope.Create(MeshMessageTypes.RpcResponse,
                                                           new RpcResponsePayload(corrId,
                                                                                  false,
                                                                                  MeshEnvelope.EmptyObject,
                                                                                  $"Peer '{nodeName}' disconnected.")),
                                       CancellationToken.None);
                }
            }
            else if (string.Equals(route.CallerNode, nodeName, StringComparison.OrdinalIgnoreCase))
            {
                if (_rpcs.TryRemove(corrId, out _) && _nodes.TryGetValue(route.TargetNode, out var target))
                {
                    await TrySendAsync(target.Channel,
                                       MeshEnvelope.Create(MeshMessageTypes.RpcCancel, new RpcCancelPayload(corrId)),
                                       CancellationToken.None);
                }
            }
        }

        foreach (var (streamId, route) in _streams)
        {
            var isCaller = string.Equals(route.CallerNode, nodeName, StringComparison.OrdinalIgnoreCase);
            var isTarget = string.Equals(route.TargetNode, nodeName, StringComparison.OrdinalIgnoreCase);
            if (!isCaller && !isTarget)
            {
                continue;
            }

            if (_streams.TryRemove(streamId, out _))
            {
                var otherName = isCaller ? route.TargetNode : route.CallerNode;
                if (_nodes.TryGetValue(otherName, out var other))
                {
                    await TrySendAsync(other.Channel,
                                       MeshEnvelope.Create(MeshMessageTypes.StreamClose,
                                                           new StreamClosePayload(streamId,
                                                                                  false,
                                                                                  MeshEnvelope.EmptyObject,
                                                                                  $"Peer '{nodeName}' disconnected during stream transfer.")),
                                       CancellationToken.None);
                }
            }
        }
    }

    private async Task BroadcastPeersAsync(string? excludeNode, CancellationToken cancellationToken)
    {
        await _membership.WaitAsync(cancellationToken);
        try
        {
            await SendPeerSnapshotAsync(excludeNode, cancellationToken);
        }
        finally
        {
            _membership.Release();
        }
    }

    private Task SendPeerSnapshotAsync(string? excludeNode, CancellationToken cancellationToken)
    {
        var envelope = MeshEnvelope.Create(MeshMessageTypes.PeersUpdated,
                                           new PeersUpdatedPayload(OnlineNodes,
                                                                   OnlinePeerInfos,
                                                                   KnownNodes,
                                                                   _knownNodes.ExpiredNames));
        var recipients = _nodes.Values
            .Where(n => excludeNode is null || !string.Equals(n.Name, excludeNode, StringComparison.OrdinalIgnoreCase))
            .ToList();

        return Task.WhenAll(recipients.Select(n => TrySendAsync(n.Channel, envelope, cancellationToken)));
    }

    private static async Task<bool> TrySendAsync(WebSocketJsonChannel channel,
                                                 MeshEnvelope envelope,
                                                 CancellationToken cancellationToken)
    {
        try
        {
            await channel.SendAsync(envelope, cancellationToken);
            return true;
        }
        catch (Exception)
        {
            return false;
        }
    }

    // The lane can dispose its token source while it ends on its own.
    private static async Task StopLaneAsync(LaneConnection lane)
    {
        try
        {
            await lane.Stop.CancelAsync();
        }
        catch (ObjectDisposedException)
        {
        }
    }

    private static async Task<bool> TrySendBinaryAsync(WebSocketJsonChannel channel,
                                                       byte[] frame,
                                                       CancellationToken cancellationToken)
    {
        try
        {
            await channel.SendBinaryAsync(frame, cancellationToken);

            return true;
        }
        catch (Exception)
        {
            return false;
        }
    }

    private sealed record ConnectedNode(string Name,
                                        string NodeId,
                                        PeerCapabilities Capabilities,
                                        DateTimeOffset ConnectedUtc,
                                        WebSocketJsonChannel Channel)
    {
        /// <summary>Extra data connections by lane number (1-based).</summary>
        public ConcurrentDictionary<int, LaneConnection> Lanes { get; } = new();
    }

    private sealed record LaneConnection(WebSocketJsonChannel Channel, CancellationTokenSource Stop);

    private sealed record ActiveTask(string TaskId, string CallerNode, string TargetNode);

    private sealed record ActiveRoute(string CallerNode, string TargetNode);

    private sealed class ActiveStreamRoute(string callerNode, string targetNode)
    {
        private int _callerClosed;
        private int _targetClosed;
        private WebSocketJsonChannel? _toTarget;
        private WebSocketJsonChannel? _toCaller;

        /// <summary>Fixes the connection for one direction on first use and returns it.</summary>
        public WebSocketJsonChannel PinForward(bool toTarget, WebSocketJsonChannel candidate) =>
            toTarget
                ? Interlocked.CompareExchange(ref _toTarget, candidate, null) ?? candidate
                : Interlocked.CompareExchange(ref _toCaller, candidate, null) ?? candidate;

        /// <summary>The pinned connection for messages from the caller (true) or from the target (false).</summary>
        public WebSocketJsonChannel? PinnedForward(bool fromCaller) =>
            fromCaller ? Volatile.Read(ref _toTarget) : Volatile.Read(ref _toCaller);

        public string CallerNode { get; } = callerNode;

        public string TargetNode { get; } = targetNode;

        public bool MarkClosed(bool isCaller)
        {
            if (isCaller)
            {
                Volatile.Write(ref _callerClosed, 1);
            }
            else
            {
                Volatile.Write(ref _targetClosed, 1);
            }

            return Volatile.Read(ref _callerClosed) != 0 && Volatile.Read(ref _targetClosed) != 0;
        }
    }
}
