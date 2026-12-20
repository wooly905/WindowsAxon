using System.Text.Json;

namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public sealed record PublishLatestRequest(long ClientId, long Sequence, JsonElement Result);

public sealed record RegisterClientRequest(string StartupId);

public sealed record PublishLatestResponse(bool Success, long Index, string? Error = null);

public sealed record LatestResultSnapshot(string? ResultJson,
                                          long ResultIndex,
                                          IReadOnlyList<ClientSessionSnapshot> Sessions);

public sealed record ClientSessionSnapshot(long ClientId,
                                           long LastSequence,
                                           PublishLatestResponse? LastResponse,
                                           string? StartupId = null);

public sealed class LatestResultState : IReplicatedState<LatestResultSnapshot>
{
    public const int MaxSessions = 1024;

    private readonly LinkedList<ClientSessionSnapshot> _sessions = new();
    private readonly Dictionary<long, LinkedListNode<ClientSessionSnapshot>> _sessionById = [];

    public string? ResultJson { get; private set; }

    public long ResultIndex { get; private set; }

    public void Apply(RaftLogEntry entry)
    {
        ArgumentNullException.ThrowIfNull(entry);

        switch (entry.Kind)
        {
            case "noop":
                break;
            case "register":
                Register(entry.Index, entry.Payload);
                break;
            case "publish":
                var request = JsonSerializer.Deserialize<PublishLatestRequest>(entry.Payload,
                                                                                 MeshEnvelope.JsonOptions);

                if (request is null)
                {
                    throw new InvalidDataException("Invalid publish entry in committed Raft log.");
                }

                Publish(entry.Index, request);
                break;
            default:
                throw new InvalidDataException($"Unknown committed Raft entry kind '{entry.Kind}'.");
        }
    }

    public PublishLatestResponse GetResponse(long clientId, long sequence)
    {
        if (!_sessionById.TryGetValue(clientId, out var session))
        {
            return new PublishLatestResponse(false, 0, "SESSION_EXPIRED");
        }

        if (sequence < session.Value.LastSequence)
        {
            return new PublishLatestResponse(false, 0, "STALE_SEQUENCE");
        }

        if (sequence != session.Value.LastSequence || session.Value.LastResponse is null)
        {
            return new PublishLatestResponse(false, 0, "RESULT_UNKNOWN");
        }

        return session.Value.LastResponse;
    }

    public long? GetClientId(string startupId) =>
        _sessions.FirstOrDefault(session => session.StartupId == startupId)?.ClientId;

    public LatestResultSnapshot CreateSnapshot() => new(ResultJson, ResultIndex, [.. _sessions]);

    public void Restore(LatestResultSnapshot snapshot)
    {
        ArgumentNullException.ThrowIfNull(snapshot);
        _sessions.Clear();
        _sessionById.Clear();
        ResultJson = snapshot.ResultJson;
        ResultIndex = snapshot.ResultIndex;

        foreach (var session in snapshot.Sessions)
        {
            AddSession(session);
        }
    }

    private void Register(long clientId, string startupId)
    {
        if (_sessionById.ContainsKey(clientId)
            || (!string.IsNullOrEmpty(startupId) && GetClientId(startupId) is not null))
        {
            return;
        }

        AddSession(new ClientSessionSnapshot(clientId, 0, null, startupId));

        if (_sessions.Count > MaxSessions)
        {
            var oldest = _sessions.First!;
            _sessionById.Remove(oldest.Value.ClientId);
            _sessions.RemoveFirst();
        }
    }

    private void Publish(long index, PublishLatestRequest request)
    {
        if (!_sessionById.TryGetValue(request.ClientId, out var node))
        {
            return;
        }

        if (request.Sequence <= node.Value.LastSequence)
        {
            Touch(node);

            return;
        }

        if (request.Sequence != node.Value.LastSequence + 1)
        {
            return;
        }

        ResultJson = request.Result.GetRawText();
        ResultIndex = index;
        node.Value = node.Value with
        {
            LastSequence = request.Sequence,
            LastResponse = new PublishLatestResponse(true, index),
        };
        Touch(node);
    }

    private void AddSession(ClientSessionSnapshot session)
    {
        var node = _sessions.AddLast(session);
        _sessionById.Add(session.ClientId, node);
    }

    private void Touch(LinkedListNode<ClientSessionSnapshot> node)
    {
        _sessions.Remove(node);
        _sessions.AddLast(node);
    }
}
