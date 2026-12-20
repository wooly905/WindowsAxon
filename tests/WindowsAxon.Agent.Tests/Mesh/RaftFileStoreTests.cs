using System.Text.Json;
using WindowsAxon.Mesh.PeerToPeer.Consensus;

namespace WindowsAxon.Agent.Tests.Mesh;

public sealed class RaftFileStoreTests
{
    [Fact]
    public void RestoresCommittedStateAfterSnapshotAndTornWalTail()
    {
        var folder = Directory.CreateTempSubdirectory("windowsaxon-raft-").FullName;

        try
        {
            var store = new RaftFileStore(folder, "cluster-a");
            var core = new RaftCore("A", ["A"], 150, 50);
            var result = new LatestResultState();
            Apply(store, result, core.Tick(150));
            Apply(store, result, core.Propose("register", ""));
            Apply(store,
                  result,
                  core.Propose("publish",
                               JsonSerializer.Serialize(new PublishLatestRequest(2,
                                                                                 1,
                                                                                 JsonSerializer.SerializeToElement("before")))));
            store.Compact(core, result);
            Apply(store,
                  result,
                  core.Propose("publish",
                               JsonSerializer.Serialize(new PublishLatestRequest(2,
                                                                                 2,
                                                                                 JsonSerializer.SerializeToElement("after")))));

            using (var wal = new FileStream(Path.Combine(folder, "raft.wal"), FileMode.Append, FileAccess.Write))
            {
                wal.Write([1, 2, 3]);
            }

            var restartedStore = new RaftFileStore(folder, "cluster-a");
            var recovered = restartedStore.Load();
            var restoredResult = new LatestResultState();
            restoredResult.Restore(recovered.Snapshot!.Result);
            var restoredCore = new RaftCore("A", ["A"], 150, 50, recovered.State);

            foreach (var entry in restoredCore.Tick(0).AppliedEntries)
            {
                restoredResult.Apply(entry);
            }

            Assert.Equal("\"after\"", restoredResult.ResultJson);
            Assert.Equal(new PublishLatestResponse(true, 4), restoredResult.GetResponse(2, 2));

            Apply(restartedStore, restoredResult, restoredCore.Tick(150));
            Apply(restartedStore,
                  restoredResult,
                  restoredCore.Propose("publish",
                                       JsonSerializer.Serialize(new PublishLatestRequest(2,
                                                                                         3,
                                                                                         JsonSerializer.SerializeToElement("new")))));
            var secondRecovery = new RaftFileStore(folder, "cluster-a").Load();

            Assert.Equal(6, secondRecovery.State.CommitIndex);
        }
        finally
        {
            Directory.Delete(folder, recursive: true);
        }
    }

    [Fact]
    public void RejectsWalFromAnotherCluster()
    {
        var folder = Directory.CreateTempSubdirectory("windowsaxon-raft-").FullName;

        try
        {
            var store = new RaftFileStore(folder, "cluster-a");
            var core = new RaftCore("A", ["A"], 150, 50);
            store.Persist(core.Tick(150).State);

            Assert.Throws<InvalidDataException>(() => new RaftFileStore(folder, "cluster-b").Load());
        }
        finally
        {
            Directory.Delete(folder, recursive: true);
        }
    }

    [Fact]
    public void RejectsChangedVoterListOrLocalIdentity()
    {
        var folder = Directory.CreateTempSubdirectory("windowsaxon-raft-membership-").FullName;

        try
        {
            var store = new RaftFileStore(folder, "cluster-a", "A", RaftMembership.Hash(["A", "B", "C"]));
            var core = new RaftCore("A", ["A", "B", "C"], 150, 50);
            store.Persist(core.Step(new RaftMessage(RaftMessageType.RequestVote, "B", "A", 1), 150).State);

            Assert.Throws<InvalidDataException>(() => new RaftFileStore(folder,
                                                                        "cluster-a",
                                                                        "B",
                                                                        RaftMembership.Hash(["A", "B", "C"])).Load());
            Assert.Throws<InvalidDataException>(() => new RaftFileStore(folder,
                                                                        "cluster-a",
                                                                        "A",
                                                                        RaftMembership.Hash(["A", "B", "D"])).Load());
        }
        finally
        {
            Directory.Delete(folder, recursive: true);
        }
    }

    [Fact]
    public void RecoversNewSnapshotWithOldWalDuringCompaction()
    {
        var folder = Directory.CreateTempSubdirectory("windowsaxon-raft-switch-").FullName;

        try
        {
            var store = new RaftFileStore(folder, "cluster-a");
            var core = new RaftCore("A", ["A"], 150, 50);
            var result = new LatestResultState();
            Apply(store, result, core.Tick(150));
            Apply(store, result, core.Propose("register", ""));
            Apply(store,
                  result,
                  core.Propose("publish",
                               JsonSerializer.Serialize(new PublishLatestRequest(2,
                                                                                 1,
                                                                                 JsonSerializer.SerializeToElement("old")))));
            store.Compact(core, result);
            Apply(store,
                  result,
                  core.Propose("publish",
                               JsonSerializer.Serialize(new PublishLatestRequest(2,
                                                                                 2,
                                                                                 JsonSerializer.SerializeToElement("new")))));
            var oldWal = File.ReadAllBytes(Path.Combine(folder, "raft.wal"));
            store.Compact(core, result);
            File.WriteAllBytes(Path.Combine(folder, "raft.wal"), oldWal);

            var recovered = new RaftFileStore(folder, "cluster-a").Load();
            Assert.Equal("\"new\"", recovered.Snapshot!.Result.ResultJson);
            Assert.Equal(new PublishLatestResponse(true, 4),
                         recovered.Snapshot.Result.Sessions.Single().LastResponse);
            Assert.Equal(4, recovered.State.SnapshotIndex);
        }
        finally
        {
            Directory.Delete(folder, recursive: true);
        }
    }

    private static void Apply(RaftFileStore store, LatestResultState state, RaftEffect effect)
    {
        store.Persist(effect.State);

        foreach (var entry in effect.AppliedEntries)
        {
            state.Apply(entry);
        }
    }
}
