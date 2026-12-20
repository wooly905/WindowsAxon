using System.Collections.Concurrent;
using System.Net.Sockets;
using WindowsAxon.Mesh.PeerToPeer.Consensus;

namespace WindowsAxon.Mesh.PeerToPeer;

public sealed record RaftOpenPayload(string ClusterId, string VoterId, string VotersHash);

public sealed record RaftAcceptedPayload(bool Accepted);

public sealed record RaftSnapshotChunk(long LeaderTerm,
                                       long Index,
                                       long LastIncludedTerm,
                                       long Offset,
                                       string DataBase64,
                                       bool Done);

public sealed record RaftSnapshotAck(long LeaderTerm, long Index);

public sealed record RaftWirePayload<T>(string ClusterId, string VotersHash, T Data);

public sealed partial class PeerMeshNode
{
    private readonly ConcurrentDictionary<string, DiscoveredPeer> _raftEndpoints = new(StringComparer.Ordinal);
    private readonly ConcurrentDictionary<string, RaftLink> _raftLinks = new(StringComparer.Ordinal);
    private readonly object _raftLinkGate = new();
    private string? _raftClusterId;
    private string? _raftVotersHash;
    private HashSet<string>? _raftVoters;
    private Func<RaftMessage, CancellationToken, Task>? _raftMessageHandler;
    private Func<string, RaftSnapshotChunk, CancellationToken, Task>? _raftSnapshotHandler;
    private Func<string, RaftSnapshotAck, CancellationToken, Task>? _raftSnapshotAckHandler;

    public void ConfigureRaft(string clusterId,
                              IReadOnlyList<string> voters,
                              Func<RaftMessage, CancellationToken, Task> onMessage,
                              Func<string, RaftSnapshotChunk, CancellationToken, Task> onSnapshot,
                              Func<string, RaftSnapshotAck, CancellationToken, Task> onSnapshotAck)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(clusterId);
        ArgumentNullException.ThrowIfNull(voters);
        ArgumentNullException.ThrowIfNull(onMessage);
        ArgumentNullException.ThrowIfNull(onSnapshot);
        ArgumentNullException.ThrowIfNull(onSnapshotAck);

        if (_started || _raftClusterId is not null)
        {
            throw new InvalidOperationException("Raft must be configured once before the peer node starts.");
        }

        var configured = new HashSet<string>(voters, StringComparer.Ordinal);

        if (configured.Count != voters.Count || !configured.Contains(_instanceId))
        {
            throw new ArgumentException("The voter list must be unique and include this node.", nameof(voters));
        }

        _raftClusterId = clusterId;
        _raftVoters = configured;
        _raftVotersHash = RaftMembership.Hash(voters);
        _raftMessageHandler = onMessage;
        _raftSnapshotHandler = onSnapshot;
        _raftSnapshotAckHandler = onSnapshotAck;
    }

    public Task SendRaftAsync(RaftMessage message, CancellationToken cancellationToken = default) =>
        SendRaftEnvelopeAsync(message.To,
                              MeshEnvelope.Create(MeshMessageTypes.RaftMessage,
                                                  new RaftWirePayload<RaftMessage>(_raftClusterId!, _raftVotersHash!, message)),
                              cancellationToken);

    public Task SendRaftSnapshotAsync(string voterId,
                                      RaftSnapshotChunk chunk,
                                      CancellationToken cancellationToken = default) =>
        SendRaftEnvelopeAsync(voterId,
                              MeshEnvelope.Create(MeshMessageTypes.RaftSnapshotChunk,
                                                  new RaftWirePayload<RaftSnapshotChunk>(_raftClusterId!,
                                                                                         _raftVotersHash!,
                                                                                         chunk)),
                              cancellationToken);

    public Task SendRaftSnapshotAckAsync(string voterId,
                                         RaftSnapshotAck ack,
                                         CancellationToken cancellationToken = default) =>
        SendRaftEnvelopeAsync(voterId,
                              MeshEnvelope.Create(MeshMessageTypes.RaftSnapshotAck,
                                                  new RaftWirePayload<RaftSnapshotAck>(_raftClusterId!,
                                                                                       _raftVotersHash!,
                                                                                       ack)),
                              cancellationToken);

    private void RememberRaftEndpoint(DiscoveredPeer peer)
    {
        if (_raftVoters?.Contains(peer.InstanceId) == true)
        {
            _raftEndpoints[peer.InstanceId] = peer;
        }
    }

    private void ForgetRaftEndpoint(string voterId)
    {
        _raftEndpoints.TryRemove(voterId, out _);

        lock (_raftLinkGate)
        {
            if (_raftLinks.TryRemove(voterId, out var link))
            {
                link.Dispose();
            }
        }
    }

    private async Task SendRaftEnvelopeAsync(string voterId,
                                             MeshEnvelope envelope,
                                             CancellationToken cancellationToken)
    {
        if (_raftClusterId is null || _raftVoters?.Contains(voterId) != true)
        {
            throw new InvalidOperationException("The target is not a configured Raft voter.");
        }

        if (!_raftLinks.TryGetValue(voterId, out var link))
        {
            link = await ConnectRaftAsync(voterId, cancellationToken);
        }

        try
        {
            await link.Channel.SendAsync(envelope, cancellationToken);
        }
        catch (Exception)
        {
            RemoveRaftLink(voterId, link);
            throw;
        }
    }

    private async Task<RaftLink> ConnectRaftAsync(string voterId, CancellationToken cancellationToken)
    {
        if (_raftLinks.TryGetValue(voterId, out var existing))
        {
            return existing;
        }

        if (!_raftEndpoints.TryGetValue(voterId, out var endpoint))
        {
            throw new InvalidOperationException($"No endpoint is known for voter '{voterId}'.");
        }

        var (tcp, channel) = await ConnectToPeerAsync(endpoint, cancellationToken);

        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, _lifetime.Token);
            timeout.CancelAfter(TimeSpan.FromSeconds(1));
            await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.RaftOpen,
                                                        new RaftOpenPayload(_raftClusterId!,
                                                                            _instanceId,
                                                                            _raftVotersHash!)),
                                    timeout.Token);
            var reply = await channel.ReceiveAsync(timeout.Token);

            if (reply?.Type != MeshMessageTypes.RaftAccepted
                || reply.DeserializePayload<RaftAcceptedPayload>()?.Accepted != true)
            {
                throw new InvalidOperationException($"Raft voter '{voterId}' rejected this cluster configuration.");
            }

            var link = new RaftLink(tcp, channel, outbound: true);
            var selected = RegisterRaftLink(voterId, link);

            if (ReferenceEquals(selected, link))
            {
                _ = Task.Run(() => ReceiveRaftLoopAsync(voterId, link, _lifetime.Token), CancellationToken.None);
            }

            return selected;
        }
        catch
        {
            channel.Dispose();
            tcp.Dispose();
            throw;
        }
    }

    private async Task HandleIncomingRaftAsync(TcpClient tcp,
                                               EncryptedJsonChannel channel,
                                               RaftOpenPayload open,
                                               CancellationToken cancellationToken)
    {
        var accepted = _raftClusterId == open.ClusterId
                       && _raftVotersHash == open.VotersHash
                       && _raftVoters?.Contains(open.VoterId) == true
                       && open.VoterId != _instanceId;
        try
        {
            await channel.SendAsync(MeshEnvelope.Create(MeshMessageTypes.RaftAccepted, new RaftAcceptedPayload(accepted)),
                                    cancellationToken);

            if (!accepted)
            {
                return;
            }

            var link = new RaftLink(tcp, channel, outbound: false);

            if (!ReferenceEquals(RegisterRaftLink(open.VoterId, link), link))
            {
                return;
            }

            await ReceiveRaftLoopAsync(open.VoterId, link, cancellationToken);
        }
        finally
        {
            channel.Dispose();
            tcp.Dispose();
        }
    }

    private async Task ReceiveRaftLoopAsync(string voterId, RaftLink link, CancellationToken cancellationToken)
    {
        try
        {
            while (!cancellationToken.IsCancellationRequested)
            {
                var envelope = await link.Channel.ReceiveAsync(cancellationToken);

                if (envelope is null)
                {
                    break;
                }

                switch (envelope.Type)
                {
                    case MeshMessageTypes.RaftMessage:
                        if (envelope.DeserializePayload<RaftWirePayload<RaftMessage>>() is { } message
                            && message.ClusterId == _raftClusterId
                            && message.VotersHash == _raftVotersHash
                            && message.Data.From == voterId)
                        {
                            await _raftMessageHandler!(message.Data, cancellationToken);
                        }
                        break;
                    case MeshMessageTypes.RaftSnapshotChunk:
                        if (envelope.DeserializePayload<RaftWirePayload<RaftSnapshotChunk>>() is { } chunk
                            && chunk.ClusterId == _raftClusterId
                            && chunk.VotersHash == _raftVotersHash)
                        {
                            await _raftSnapshotHandler!(voterId, chunk.Data, cancellationToken);
                        }
                        break;
                    case MeshMessageTypes.RaftSnapshotAck:
                        if (envelope.DeserializePayload<RaftWirePayload<RaftSnapshotAck>>() is { } ack
                            && ack.ClusterId == _raftClusterId
                            && ack.VotersHash == _raftVotersHash)
                        {
                            await _raftSnapshotAckHandler!(voterId, ack.Data, cancellationToken);
                        }
                        break;
                }
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
        catch (Exception ex)
        {
            System.Diagnostics.Trace.TraceError($"Raft link to '{voterId}' failed: {ex}");
        }
        finally
        {
            RemoveRaftLink(voterId, link);
        }
    }

    private RaftLink RegisterRaftLink(string voterId, RaftLink link)
    {
        lock (_raftLinkGate)
        {
            if (_raftLinks.TryGetValue(voterId, out var previous))
            {
                var preferOutbound = string.CompareOrdinal(_instanceId, voterId) < 0;

                if (previous.Outbound == preferOutbound || link.Outbound != preferOutbound)
                {
                    link.Dispose();

                    return previous;
                }

                _raftLinks[voterId] = link;
                previous.Dispose();

                return link;
            }

            _raftLinks[voterId] = link;

            return link;
        }
    }

    private void RemoveRaftLink(string voterId, RaftLink link)
    {
        lock (_raftLinkGate)
        {
            ((ICollection<KeyValuePair<string, RaftLink>>)_raftLinks).Remove(new KeyValuePair<string, RaftLink>(voterId, link));
            link.Dispose();
        }
    }

    private void CloseRaftLinks()
    {
        lock (_raftLinkGate)
        {
            foreach (var link in _raftLinks.Values)
            {
                link.Dispose();
            }

            _raftLinks.Clear();
        }
    }

    private sealed class RaftLink(TcpClient tcp, EncryptedJsonChannel channel, bool outbound) : IDisposable
    {
        public EncryptedJsonChannel Channel { get; } = channel;
        public bool Outbound { get; } = outbound;

        public void Dispose()
        {
            Channel.Dispose();
            tcp.Dispose();
        }
    }
}
