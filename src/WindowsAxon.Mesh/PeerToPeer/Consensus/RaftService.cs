using System.Net.Sockets;
using System.Collections.Concurrent;
using System.Text;
using System.Text.Json;
using WindowsAxon.Mesh.PeerToPeer;

namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public sealed class RaftService : IConsensusLog, IAsyncDisposable
{
    private const int MaxEntryBytes = 64 * 1024;
    private const int SnapshotChunkBytes = 64 * 1024;
    private static readonly TimeSpan ClientTimeout = TimeSpan.FromSeconds(5);
    private static readonly TimeSpan SnapshotAckTimeout = TimeSpan.FromSeconds(5);
    private readonly PeerMeshNode _peer;
    private readonly IReadOnlyList<string> _voters;
    private readonly RaftCore _core;
    private readonly RaftFileStore _store;
    private readonly LatestResultState _result = new();
    private readonly TimeProvider _time;
    private readonly string _startupId = Guid.NewGuid().ToString("N");
    private readonly long _startedAt;
    private readonly SemaphoreSlim _gate = new(1, 1);
    private readonly SemaphoreSlim _clientGate = new(1, 1);
    private readonly CancellationTokenSource _lifetime = new();
    private readonly Dictionary<long, TaskCompletionSource<bool>> _commands = [];
    private readonly Dictionary<string, TaskCompletionSource<string?>> _reads = new(StringComparer.Ordinal);
    private readonly Dictionary<string, MemoryStream> _incomingSnapshots = new(StringComparer.Ordinal);
    private readonly ConcurrentDictionary<string, byte> _sendingSnapshots = new(StringComparer.Ordinal);
    private readonly ConcurrentDictionary<string, (long Index, long RetryAfterMs)> _awaitingSnapshotAcks = new(StringComparer.Ordinal);
    private readonly List<Task> _snapshotTasks = [];
    private Task? _tickTask;
    private Task? _registrationTask;
    private long _clientId;
    private long _sequence = 1;
    private string? _pendingJson;
    private RaftRole _reportedRole;
    private string? _reportedLeaderId;
    private int _statusDirty;

    public event Action? StatusChanged;

    public RaftService(PeerMeshNode peer,
                       string clusterId,
                       IReadOnlyList<string> voters,
                       string dataFolder,
                       TimeProvider? time = null,
                       int electionTimeoutMs = 0)
    {
        ArgumentNullException.ThrowIfNull(peer);
        ArgumentException.ThrowIfNullOrWhiteSpace(clusterId);
        ArgumentNullException.ThrowIfNull(voters);
        ArgumentException.ThrowIfNullOrWhiteSpace(dataFolder);
        _peer = peer;
        _voters = voters.ToArray();
        _time = time ?? TimeProvider.System;
        _startedAt = _time.GetTimestamp();
        _store = new RaftFileStore(dataFolder,
                                   clusterId,
                                   peer.NodeId,
                                   RaftMembership.Hash(voters));
        var recovery = _store.Load();

        if (recovery.Snapshot is not null)
        {
            _result.Restore(recovery.Snapshot.Result);
        }

        _core = new RaftCore(peer.NodeId,
                             voters,
                             electionTimeoutMs == 0 ? Random.Shared.Next(2000, 4001) : electionTimeoutMs,
                             500,
                             recovery.State);
        ApplyRecovered(_core.Tick(0));
        peer.ConfigureRaft(clusterId, voters, OnRaftMessageAsync, OnSnapshotAsync, OnSnapshotAckAsync);
        peer.RegisterRpcHandler("result.register_client", RegisterClientRpcAsync);
        peer.RegisterRpcHandler("result.publish_latest", PublishRpcAsync);
        peer.RegisterRpcHandler("result.get_latest", GetLatestRpcAsync);
    }

    public RaftRole Role => _core.Role;

    public bool IsReady => _core.IsReady;

    internal long LastApplied => _core.LastApplied;

    public string? LeaderId => _core.LeaderId;

    public int OnlineVoters => 1 + _peer.PeerInfos.Count(info => info.NodeId != _peer.NodeId
                                                               && _voters.Contains(info.NodeId, StringComparer.Ordinal));

    public void Start()
    {
        if (_tickTask is not null)
        {
            throw new InvalidOperationException("Raft service has already started.");
        }

        _tickTask = Task.Run(TickLoopAsync);
        _registrationTask = Task.Run(RegisterLoopAsync);
    }

    public void ValidateStore(RaftFileStore candidate)
    {
        ArgumentNullException.ThrowIfNull(candidate);
        _gate.Wait();

        try
        {
            candidate.Load();
        }
        finally
        {
            _gate.Release();
        }
    }

    private async Task RegisterLoopAsync()
    {
        try
        {
            while (!_lifetime.IsCancellationRequested && _clientId == 0)
            {
                await _clientGate.WaitAsync(_lifetime.Token);

                try
                {
                    if (_clientId == 0)
                    {
                        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(_lifetime.Token);
                        timeout.CancelAfter(ClientTimeout);
                        var response = await InvokeLeaderAsync("result.register_client",
                                                               RegistrationPayload(),
                                                               timeout.Token);

                        if (response.Success && response.Payload.TryGetProperty("clientId", out var id))
                        {
                            _clientId = id.GetInt64();
                            _sequence = 1;
                        }
                    }
                }
                catch (OperationCanceledException) when (!_lifetime.IsCancellationRequested)
                {
                }
                finally
                {
                    _clientGate.Release();
                }

                if (_clientId == 0)
                {
                    await Task.Delay(TimeSpan.FromMilliseconds(500), _time, _lifetime.Token);
                }
            }
        }
        catch (OperationCanceledException) when (_lifetime.IsCancellationRequested)
        {
        }
    }

    public async Task<PublishLatestResponse> PublishAsync(JsonElement value, CancellationToken cancellationToken = default)
    {
        await _clientGate.WaitAsync(cancellationToken);

        try
        {
            var json = value.GetRawText();

            if (_pendingJson is not null && _pendingJson != json)
            {
                return new PublishLatestResponse(false, 0, "Previous publish result is unknown; retry the same value first.");
            }

            if (_clientId == 0)
            {
                using var registrationTimeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                registrationTimeout.CancelAfter(ClientTimeout);
                RpcResult registered;

                try
                {
                    registered = await InvokeLeaderAsync("result.register_client",
                                                         RegistrationPayload(),
                                                         registrationTimeout.Token);
                }
                catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
                {
                    return new PublishLatestResponse(false, 0, "NO_LEADER");
                }

                if (!registered.Success || !registered.Payload.TryGetProperty("clientId", out var id))
                {
                    return new PublishLatestResponse(false, 0, registered.Error ?? "No leader is available.");
                }

                _clientId = id.GetInt64();
                _sequence = 1;
            }

            var request = new PublishLatestRequest(_clientId, _sequence, value);
            var payload = JsonSerializer.SerializeToElement(request, MeshEnvelope.JsonOptions);

            if (_pendingJson is null)
            {
                _pendingJson = json;
            }

            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(ClientTimeout);
            RpcResult response;

            try
            {
                response = await InvokeLeaderAsync("result.publish_latest", payload, timeout.Token);
            }
            catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
            {
                return new PublishLatestResponse(false, 0, "RESULT_UNKNOWN");
            }

            if (!response.Success)
            {
                if (response.Error == "SESSION_EXPIRED")
                {
                    _clientId = 0;
                    _sequence = 1;
                    _pendingJson = null;

                    return new PublishLatestResponse(false, 0, "RESULT_UNKNOWN");
                }

                if (response.Error == "RESULT_UNKNOWN")
                {
                    return new PublishLatestResponse(false, 0, "RESULT_UNKNOWN");
                }

                _pendingJson = null;

                return new PublishLatestResponse(false, 0, response.Error);
            }

            var result = response.Payload.Deserialize<PublishLatestResponse>(MeshEnvelope.JsonOptions)!;
            _sequence++;
            _pendingJson = null;

            return result;
        }
        finally
        {
            _clientGate.Release();
        }
    }

    public async Task<JsonElement?> GetLatestAsync(CancellationToken cancellationToken = default)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(ClientTimeout);
        RpcResult response;

        try
        {
            response = await InvokeLeaderAsync("result.get_latest", MeshEnvelope.EmptyObject, timeout.Token);
        }
        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
        {
            throw new InvalidOperationException("NO_QUORUM");
        }

        if (!response.Success)
        {
            throw new InvalidOperationException(response.Error);
        }

        return response.Payload.TryGetProperty("result", out var value)
            && value.ValueKind != JsonValueKind.Null
            ? value.Clone()
            : null;
    }

    private async Task TickLoopAsync()
    {
        using var timer = new PeriodicTimer(TimeSpan.FromMilliseconds(50), _time);
        RaftEffect? pendingEffect = null;

        try
        {
            while (await timer.WaitForNextTickAsync(_lifetime.Token))
            {
                await _gate.WaitAsync(_lifetime.Token);
                RaftEffect? effect = pendingEffect;

                try
                {
                    effect ??= _core.Tick(NowMs());
                    Apply(effect);
                    pendingEffect = null;
                }
                catch (IOException ex)
                {
                    pendingEffect = effect;
                    System.Diagnostics.Trace.TraceError($"Raft tick storage failed: {ex}");

                    continue;
                }
                finally
                {
                    _gate.Release();
                }

                EmitStatus();
                await DispatchAsync(effect, _lifetime.Token);
            }
        }
        catch (OperationCanceledException) when (_lifetime.IsCancellationRequested)
        {
        }
    }

    private async Task OnRaftMessageAsync(RaftMessage message, CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);
        RaftEffect effect;

        try
        {
            if (_lifetime.IsCancellationRequested)
            {
                return;
            }

            effect = _core.Step(message, NowMs());
            Apply(effect);
        }
        finally
        {
            _gate.Release();
        }

        EmitStatus();
        await DispatchAsync(effect, cancellationToken);
    }

    private async Task OnSnapshotAsync(string voterId,
                                       RaftSnapshotChunk chunk,
                                       CancellationToken cancellationToken)
    {
        if (chunk.LeaderTerm >= _core.Term && chunk.Index <= _core.LastApplied)
        {
            if (chunk.Done)
            {
                await _peer.SendRaftSnapshotAckAsync(voterId,
                                                     new RaftSnapshotAck(chunk.LeaderTerm, chunk.Index),
                                                     cancellationToken);
            }

            return;
        }

        await _gate.WaitAsync(cancellationToken);
        RaftEffect? effect = null;
        var accepted = false;

        try
        {
            if (_lifetime.IsCancellationRequested)
            {
                return;
            }

            if (chunk.LeaderTerm < _core.Term || chunk.Index <= _core.LastApplied)
            {
                return;
            }

            if (!_incomingSnapshots.TryGetValue(voterId, out var stream) || chunk.Offset == 0)
            {
                stream?.Dispose();
                stream = new MemoryStream();
                _incomingSnapshots[voterId] = stream;
            }

            if (stream.Length != chunk.Offset)
            {
                return;
            }

            var bytes = Convert.FromBase64String(chunk.DataBase64);
            stream.Write(bytes);

            if (!chunk.Done)
            {
                return;
            }

            _incomingSnapshots.Remove(voterId);
            var snapshot = _store.ImportSnapshot(stream.ToArray());
            stream.Dispose();

            if (snapshot.LastIncludedIndex != chunk.Index
                || snapshot.LastIncludedTerm != chunk.LastIncludedTerm)
            {
                throw new InvalidDataException("Raft snapshot metadata does not match the transfer.");
            }

            _result.Restore(snapshot.Result);
            effect = _core.InstallSnapshot(voterId,
                                           chunk.LeaderTerm,
                                           chunk.Index,
                                           chunk.LastIncludedTerm,
                                           NowMs());
            Apply(effect);
            accepted = true;
        }
        finally
        {
            _gate.Release();
        }

        if (effect is not null)
        {
            EmitStatus();
            await DispatchAsync(effect, cancellationToken);
        }

        if (accepted)
        {
            await _peer.SendRaftSnapshotAckAsync(voterId,
                                                 new RaftSnapshotAck(chunk.LeaderTerm, chunk.Index),
                                                 cancellationToken);
        }
    }

    private async Task OnSnapshotAckAsync(string voterId,
                                          RaftSnapshotAck ack,
                                          CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);
        RaftEffect effect;

        try
        {
            if (_lifetime.IsCancellationRequested)
            {
                return;
            }

            if (ack.LeaderTerm != _core.Term)
            {
                return;
            }

            effect = _core.SnapshotAccepted(voterId, ack.Index, NowMs());
            Apply(effect);

            if (_awaitingSnapshotAcks.TryGetValue(voterId, out var pending)
                && pending.Index <= ack.Index)
            {
                _awaitingSnapshotAcks.TryRemove(voterId, out _);
            }
        }
        finally
        {
            _gate.Release();
        }

        await DispatchAsync(effect, cancellationToken);
    }

    private async Task<RpcResult> RegisterClientRpcAsync(IncomingRpc rpc, CancellationToken cancellationToken)
    {
        if (_core.Role != RaftRole.Leader)
        {
            return await ForwardAsync(rpc, cancellationToken);
        }

        var request = rpc.Payload.Deserialize<RegisterClientRequest>(MeshEnvelope.JsonOptions);

        if (request is null || string.IsNullOrWhiteSpace(request.StartupId))
        {
            return RpcResult.Fail("Invalid client registration request.");
        }

        var prior = await GetClientIdAsync(request.StartupId, cancellationToken);

        if (prior is not null)
        {
            return RpcResult.Ok(new { ClientId = prior.Value });
        }

        var (index, committed) = await ProposeAsync("register", request.StartupId, cancellationToken);

        if (!committed)
        {
            return RpcResult.Fail(index == 0 ? "NO_LEADER" : "RESULT_UNKNOWN");
        }

        var clientId = await GetClientIdAsync(request.StartupId, cancellationToken);

        return clientId is null ? RpcResult.Fail("RESULT_UNKNOWN") : RpcResult.Ok(new { ClientId = clientId.Value });
    }

    private async Task<RpcResult> PublishRpcAsync(IncomingRpc rpc, CancellationToken cancellationToken)
    {
        if (_core.Role != RaftRole.Leader)
        {
            return await ForwardAsync(rpc, cancellationToken);
        }

        var request = rpc.Payload.Deserialize<PublishLatestRequest>(MeshEnvelope.JsonOptions);

        if (request is null || request.ClientId <= 0 || request.Sequence <= 0)
        {
            return RpcResult.Fail("Invalid publish request.");
        }

        var prior = await GetResponseAsync(request.ClientId, request.Sequence, cancellationToken);

        if (prior.Success)
        {
            return RpcResult.Ok(prior);
        }

        if (prior.Error is "SESSION_EXPIRED" or "STALE_SEQUENCE")
        {
            return RpcResult.Fail(prior.Error);
        }

        var payload = JsonSerializer.Serialize(request, MeshEnvelope.JsonOptions);

        if (Encoding.UTF8.GetByteCount(payload) > MaxEntryBytes)
        {
            return RpcResult.Fail("Result exceeds the 64 KB Raft entry limit.");
        }

        var (index, committed) = await ProposeAsync("publish", payload, cancellationToken);

        if (!committed)
        {
            return RpcResult.Fail(index == 0 ? "NO_LEADER" : "RESULT_UNKNOWN");
        }

        var response = await GetResponseAsync(request.ClientId, request.Sequence, cancellationToken);

        return response.Success ? RpcResult.Ok(response) : RpcResult.Fail(response.Error ?? "RESULT_UNKNOWN");
    }

    private async Task<RpcResult> GetLatestRpcAsync(IncomingRpc rpc, CancellationToken cancellationToken)
    {
        if (_core.Role != RaftRole.Leader)
        {
            return await ForwardAsync(rpc, cancellationToken);
        }

        var context = Guid.NewGuid().ToString("N");
        var pending = new TaskCompletionSource<string?>(TaskCreationOptions.RunContinuationsAsynchronously);
        await _gate.WaitAsync(cancellationToken);
        RaftEffect effect;

        try
        {
            if (_lifetime.IsCancellationRequested)
            {
                return RpcResult.Fail("NO_LEADER");
            }

            _reads.Add(context, pending);
            effect = _core.BeginRead(context);
            Apply(effect);
        }
        catch (InvalidOperationException)
        {
            _reads.Remove(context);

            return RpcResult.Fail("NO_LEADER");
        }
        finally
        {
            _gate.Release();
        }

        await DispatchAsync(effect, cancellationToken);

        try
        {
            var result = await pending.Task.WaitAsync(cancellationToken);

            return RpcResult.Ok(new
            {
                Result = result is null ? (JsonElement?)null : JsonSerializer.Deserialize<JsonElement>(result),
            });
        }
        catch (OperationCanceledException)
        {
            await _gate.WaitAsync();

            try
            {
                _reads.Remove(context);
            }
            finally
            {
                _gate.Release();
            }

            throw;
        }
    }

    private async Task<(long Index, bool Committed)> ProposeAsync(string kind,
                                                                   string payload,
                                                                   CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);
        RaftEffect effect;
        TaskCompletionSource<bool> pending;
        long index;

        try
        {
            if (_lifetime.IsCancellationRequested)
            {
                return (0, false);
            }

            effect = _core.Propose(kind, payload);
            index = effect.State.SnapshotIndex + effect.State.Entries.Count;
            pending = new TaskCompletionSource<bool>(TaskCreationOptions.RunContinuationsAsynchronously);
            _commands[index] = pending;
            Apply(effect);
        }
        catch (InvalidOperationException)
        {
            return (0, false);
        }
        finally
        {
            _gate.Release();
        }

        await DispatchAsync(effect, cancellationToken);

        try
        {
            await pending.Task.WaitAsync(cancellationToken);

            return (index, true);
        }
        catch (OperationCanceledException)
        {
            await _gate.WaitAsync();

            try
            {
                _commands.Remove(index);
            }
            finally
            {
                _gate.Release();
            }

            return (index, false);
        }
    }

    private async Task<PublishLatestResponse> GetResponseAsync(long clientId,
                                                                long sequence,
                                                                CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);

        try
        {
            return _result.GetResponse(clientId, sequence);
        }
        finally
        {
            _gate.Release();
        }
    }

    private async Task<long?> GetClientIdAsync(string startupId, CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);

        try
        {
            return _result.GetClientId(startupId);
        }
        finally
        {
            _gate.Release();
        }
    }

    private JsonElement RegistrationPayload() =>
        JsonSerializer.SerializeToElement(new RegisterClientRequest(_startupId), MeshEnvelope.JsonOptions);

    private async Task<RpcResult> ForwardAsync(IncomingRpc rpc, CancellationToken cancellationToken)
    {
        var leader = _core.LeaderId;

        if (leader is null)
        {
            return RpcResult.Fail("NO_LEADER");
        }

        return await _peer.InvokeConsensusRpcAsync(leader,
                                                   rpc.Topic,
                                                   rpc.Payload,
                                                   context: rpc.Context,
                                                   cancellationToken: cancellationToken);
    }

    private async Task<RpcResult> InvokeLeaderAsync(string topic,
                                                     JsonElement payload,
                                                     CancellationToken cancellationToken)
    {
        var leader = _core.LeaderId;

        if (leader is null)
        {
            return RpcResult.Fail("NO_LEADER");
        }

        if (leader == _peer.NodeId)
        {
            var rpc = new IncomingRpc(Guid.NewGuid().ToString("N"),
                                      topic,
                                      payload,
                                      MeshCallContext.CreateRoot(_peer.NodeName),
                                      (_, _, _) => Task.CompletedTask);

            return topic switch
            {
                "result.register_client" => await RegisterClientRpcAsync(rpc, cancellationToken),
                "result.publish_latest" => await PublishRpcAsync(rpc, cancellationToken),
                "result.get_latest" => await GetLatestRpcAsync(rpc, cancellationToken),
                _ => RpcResult.Fail("Unknown result RPC topic."),
            };
        }

        return await _peer.InvokeConsensusRpcAsync(leader,
                                                   topic,
                                                   payload,
                                                   cancellationToken: cancellationToken);
    }

    private void ApplyRecovered(RaftEffect effect)
    {
        foreach (var entry in effect.AppliedEntries)
        {
            _result.Apply(entry);
        }
    }

    private void Apply(RaftEffect effect)
    {
        _store.Persist(effect.State);

        foreach (var entry in effect.AppliedEntries)
        {
            _result.Apply(entry);

            if (_commands.Remove(entry.Index, out var pending))
            {
                pending.TrySetResult(true);
            }
        }

        foreach (var context in effect.ReadyReads)
        {
            if (_reads.Remove(context, out var pending))
            {
                pending.TrySetResult(_result.ResultJson);
            }
        }

        if (_core.LastApplied - _core.GetDurableState().SnapshotIndex >= 64)
        {
            _store.Compact(_core, _result);
        }

        if (_reportedRole != _core.Role || _reportedLeaderId != _core.LeaderId)
        {
            _reportedRole = _core.Role;
            _reportedLeaderId = _core.LeaderId;
            Interlocked.Exchange(ref _statusDirty, 1);
        }
    }

    private void EmitStatus()
    {
        if (Interlocked.Exchange(ref _statusDirty, 0) == 1)
        {
            StatusChanged?.Invoke();
        }
    }

    private async Task DispatchAsync(RaftEffect effect, CancellationToken cancellationToken)
    {
        if (_lifetime.IsCancellationRequested)
        {
            return;
        }

        await Task.WhenAll(effect.Messages.GroupBy(message => message.To, StringComparer.Ordinal)
            .Select(async messages =>
            {
                foreach (var message in messages)
                {
                    try
                    {
                        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                        timeout.CancelAfter(TimeSpan.FromSeconds(1));
                        await _peer.SendRaftAsync(message, timeout.Token);
                    }
                    catch (Exception ex) when (ex is IOException or SocketException or InvalidOperationException
                                                   || (ex is OperationCanceledException && !cancellationToken.IsCancellationRequested))
                    {
                        // The next heartbeat retries after discovery or reconnection.
                    }
                }
            }));

        foreach (var voter in effect.SnapshotsToSend.Distinct(StringComparer.Ordinal))
        {
            if (_sendingSnapshots.ContainsKey(voter))
            {
                continue;
            }

            if (_awaitingSnapshotAcks.TryGetValue(voter, out var pending))
            {
                if (NowMs() < pending.RetryAfterMs)
                {
                    continue;
                }

                _awaitingSnapshotAcks.TryRemove(voter, out _);
            }

            if (_sendingSnapshots.TryAdd(voter, 0))
            {
                var task = Task.Run(async () =>
                {
                    try
                    {
                        if (!await SendSnapshotAsync(voter, _lifetime.Token))
                        {
                            _awaitingSnapshotAcks.TryRemove(voter, out _);
                        }
                    }
                    catch (OperationCanceledException) when (_lifetime.IsCancellationRequested)
                    {
                    }
                    catch (Exception ex)
                    {
                        _awaitingSnapshotAcks.TryRemove(voter, out _);
                        System.Diagnostics.Trace.TraceError($"Raft snapshot transfer to '{voter}' failed: {ex}");
                    }
                    finally
                    {
                        _sendingSnapshots.TryRemove(voter, out _);
                    }
                }, CancellationToken.None);
                lock (_snapshotTasks)
                {
                    _snapshotTasks.RemoveAll(pending => pending.IsCompleted);
                    _snapshotTasks.Add(task);
                }
            }
        }
    }

    private async Task<bool> SendSnapshotAsync(string voter, CancellationToken cancellationToken)
    {
        await _gate.WaitAsync(cancellationToken);
        byte[] bytes;
        RaftDurableState state;
        long leaderTerm;

        try
        {
            bytes = _store.ExportSnapshot();
            state = _core.GetDurableState();
            leaderTerm = _core.Term;
        }
        finally
        {
            _gate.Release();
        }

        _awaitingSnapshotAcks[voter] = (state.SnapshotIndex, NowMs() + (long)SnapshotAckTimeout.TotalMilliseconds);

        for (var offset = 0; offset < bytes.Length; offset += SnapshotChunkBytes)
        {
            var length = Math.Min(SnapshotChunkBytes, bytes.Length - offset);
            var chunk = new RaftSnapshotChunk(leaderTerm,
                                              state.SnapshotIndex,
                                              state.SnapshotTerm,
                                              offset,
                                              Convert.ToBase64String(bytes, offset, length),
                                              offset + length == bytes.Length);

            try
            {
                using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                timeout.CancelAfter(TimeSpan.FromSeconds(1));
                await _peer.SendRaftSnapshotAsync(voter, chunk, timeout.Token);
            }
            catch (Exception ex) when (ex is IOException or SocketException or InvalidOperationException
                                           || (ex is OperationCanceledException && !cancellationToken.IsCancellationRequested))
            {
                return false;
            }
        }

        return true;
    }

    private long NowMs() => (long)_time.GetElapsedTime(_startedAt).TotalMilliseconds;

    public async ValueTask DisposeAsync()
    {
        await _lifetime.CancelAsync().ConfigureAwait(false);

        if (_tickTask is not null)
        {
            await _tickTask.ConfigureAwait(false);
        }

        if (_registrationTask is not null)
        {
            await _registrationTask.ConfigureAwait(false);
        }

        Task[] snapshotTasks;

        lock (_snapshotTasks)
        {
            snapshotTasks = _snapshotTasks.ToArray();
        }

        await Task.WhenAll(snapshotTasks).ConfigureAwait(false);

        await _gate.WaitAsync().ConfigureAwait(false);
        _gate.Release();

        _lifetime.Dispose();

        foreach (var stream in _incomingSnapshots.Values)
        {
            stream.Dispose();
        }
    }
}
