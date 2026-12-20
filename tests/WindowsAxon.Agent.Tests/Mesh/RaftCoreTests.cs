using WindowsAxon.Mesh.PeerToPeer.Consensus;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class RaftCoreTests
{
    private static readonly string[] Voters = ["A", "B", "C"];

    [Fact]
    public void LeaderCommitsNoOpBeforeServingWritesAndReads()
    {
        var cluster = new TestCluster();
        cluster.AdvanceTo(300);
        var leader = cluster.Nodes.Values.Single(node => node.Role == RaftRole.Leader);

        Assert.True(leader.CommitIndex > 0);

        cluster.Dispatch(leader.Propose("publish", "result-1"));
        Assert.Equal(leader.LastIndex, leader.CommitIndex);
        Assert.All(cluster.Nodes.Values, node => Assert.Equal("result-1", cluster.Applied[node].Last().Payload));

        cluster.Dispatch(leader.BeginRead("read-1"));
        Assert.Contains("read-1", cluster.ReadyReads);
    }

    [Fact]
    public void MinorityCannotCommitAndMajorityElectsNewLeader()
    {
        var cluster = new TestCluster();
        cluster.AdvanceTo(300);
        var oldLeader = cluster.Nodes.Values.Single(node => node.Role == RaftRole.Leader);
        cluster.Isolated = oldLeader.LeaderId;
        cluster.Dispatch(oldLeader.BeginRead("minority-read"));
        Assert.DoesNotContain("minority-read", cluster.ReadyReads);
        var previousCommit = oldLeader.CommitIndex;
        cluster.Dispatch(oldLeader.Propose("publish", "minority-result"));
        Assert.Equal(previousCommit, oldLeader.CommitIndex);
        cluster.AdvanceTo(900);

        Assert.Equal(RaftRole.Follower, oldLeader.Role);

        var newLeader = cluster.Nodes.Values.Single(node => node.Role == RaftRole.Leader);
        Assert.NotSame(oldLeader, newLeader);
        cluster.Dispatch(newLeader.Propose("publish", "majority-result"));
        Assert.Equal(newLeader.LastIndex, newLeader.CommitIndex);
        Assert.DoesNotContain(cluster.Applied[oldLeader], entry => entry.Payload == "majority-result");

        cluster.Isolated = null;
        cluster.AdvanceTo(1200);
        Assert.Equal(RaftRole.Leader, newLeader.Role);
        Assert.Contains(cluster.Applied[oldLeader], entry => entry.Payload == "majority-result");
    }

    [Fact]
    public void RestartDoesNotGrantTwoVotesInOneTerm()
    {
        var voter = new RaftCore("A", Voters, 150, 50);
        var first = voter.Step(new RaftMessage(RaftMessageType.RequestVote, "B", "A", 1), 100);
        Assert.True(first.Messages.Single().Granted);

        var restarted = new RaftCore("A", Voters, 150, 50, first.State);
        var second = restarted.Step(new RaftMessage(RaftMessageType.RequestVote, "C", "A", 1), 110);
        Assert.False(second.Messages.Single().Granted);
    }

    [Fact]
    public void DroppedElectionMessagesDoNotAdvanceTerms()
    {
        var cluster = new TestCluster { DropAll = true };
        cluster.AdvanceTo(400);
        Assert.All(cluster.Nodes.Values, node => Assert.Equal(0, node.Term));

        cluster.DropAll = false;
        cluster.AdvanceTo(900);
        Assert.Single(cluster.Nodes.Values, node => node.IsReady);
    }

    [Fact]
    public void LeaderRejectsPreVoteAfterElectionTimeout()
    {
        var cluster = new TestCluster();
        cluster.AdvanceTo(300);
        var leader = cluster.Nodes.Values.Single(node => node.IsReady);
        var candidate = Voters.First(id => id != leader.LeaderId);
        var request = new RaftMessage(RaftMessageType.PreVote,
                                      candidate,
                                      leader.LeaderId!,
                                      leader.Term + 1,
                                      leader.LastIndex,
                                      leader.GetTermAt(leader.LastIndex));
        var response = leader.Step(request, 1000).Messages.Single();

        Assert.False(response.Granted);
        Assert.Equal(RaftRole.Leader, leader.Role);
    }

    private sealed class TestCluster
    {
        private readonly Queue<RaftMessage> _messages = new();

        public TestCluster()
        {
            Nodes = Voters.Select((id, index) => (id, node: new RaftCore(id, Voters, 150 + index * 50, 50)))
                .ToDictionary(item => item.id, item => item.node, StringComparer.Ordinal);
            Applied = Nodes.Values.ToDictionary(node => node,
                                                _ => new List<RaftLogEntry>());
        }

        public Dictionary<string, RaftCore> Nodes { get; }

        public Dictionary<RaftCore, List<RaftLogEntry>> Applied { get; }

        public List<string> ReadyReads { get; } = [];

        public string? Isolated { get; set; }

        public bool DropAll { get; set; }

        public long NowMs { get; private set; }

        public void AdvanceTo(long targetMs)
        {
            while (NowMs < targetMs)
            {
                NowMs += 25;

                foreach (var node in Nodes.Values)
                {
                    Dispatch(node.Tick(NowMs));
                }
            }
        }

        public void Dispatch(RaftEffect effect)
        {
            foreach (var message in effect.Messages)
            {
                _messages.Enqueue(message);
            }

            ReadyReads.AddRange(effect.ReadyReads);

            while (_messages.TryDequeue(out var message))
            {
                if (DropAll || (Isolated is not null && (message.From == Isolated || message.To == Isolated)))
                {
                    continue;
                }

                var target = Nodes[message.To];
                var next = target.Step(message, NowMs);
                Applied[target].AddRange(next.AppliedEntries);

                foreach (var reply in next.Messages)
                {
                    _messages.Enqueue(reply);
                }

                ReadyReads.AddRange(next.ReadyReads);
            }
        }
    }
}
