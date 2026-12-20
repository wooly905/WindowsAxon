using System.Text.Json;

namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public interface IConsensusLog
{
    RaftRole Role { get; }

    string? LeaderId { get; }

    Task<PublishLatestResponse> PublishAsync(JsonElement value, CancellationToken cancellationToken = default);

    Task<JsonElement?> GetLatestAsync(CancellationToken cancellationToken = default);
}

public interface IReplicatedState<TSnapshot>
{
    void Apply(RaftLogEntry entry);

    TSnapshot CreateSnapshot();

    void Restore(TSnapshot snapshot);
}
