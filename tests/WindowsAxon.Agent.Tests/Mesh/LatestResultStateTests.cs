using System.Text.Json;
using WindowsAxon.Mesh.PeerToPeer.Consensus;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class LatestResultStateTests
{
    [Fact]
    public void RetryAndOlderSequenceDoNotReplaceLatestResult()
    {
        var state = new LatestResultState();
        state.Apply(new RaftLogEntry(1, 1, "register", ""));
        state.Apply(Publish(2, 1, 1, "first"));
        state.Apply(Publish(3, 1, 1, "duplicate"));
        state.Apply(Publish(4, 1, 2, "second"));
        state.Apply(Publish(5, 1, 1, "delayed"));

        Assert.Equal("\"second\"", state.ResultJson);
        Assert.Equal(4, state.ResultIndex);
        Assert.Equal(new PublishLatestResponse(true, 4), state.GetResponse(1, 2));
        Assert.Equal("STALE_SEQUENCE", state.GetResponse(1, 1).Error);
    }

    [Fact]
    public void SnapshotRestoresDeterministicSessionEviction()
    {
        var state = new LatestResultState();

        for (var index = 1; index <= LatestResultState.MaxSessions; index++)
        {
            state.Apply(new RaftLogEntry(index, 1, "register", ""));
        }

        state.Apply(Publish(1025, 2, 1, "recent"));
        var copy = new LatestResultState();
        copy.Restore(state.CreateSnapshot());
        state.Apply(new RaftLogEntry(1026, 1, "register", ""));
        copy.Apply(new RaftLogEntry(1026, 1, "register", ""));

        Assert.Equal("SESSION_EXPIRED", state.GetResponse(1, 1).Error);
        Assert.Equal(state.CreateSnapshot().Sessions, copy.CreateSnapshot().Sessions);
    }

    [Fact]
    public void RegistrationRetryReturnsFirstClientIdAfterRestore()
    {
        var state = new LatestResultState();
        state.Apply(new RaftLogEntry(1, 1, "register", "startup-a"));
        state.Apply(new RaftLogEntry(2, 1, "register", "startup-a"));
        var restored = new LatestResultState();
        restored.Restore(state.CreateSnapshot());

        Assert.Equal(1, restored.GetClientId("startup-a"));
        Assert.Single(restored.CreateSnapshot().Sessions);
    }

    private static RaftLogEntry Publish(long index, long clientId, long sequence, string result) =>
        new(index,
            1,
            "publish",
            JsonSerializer.Serialize(new PublishLatestRequest(clientId,
                                                              sequence,
                                                              JsonSerializer.SerializeToElement(result))));
}
