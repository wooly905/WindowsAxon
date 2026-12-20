namespace WindowsAxon.Mesh;

public static partial class MeshMessageTypes
{
    public const string RaftOpen = "raft_open";
    public const string RaftAccepted = "raft_accepted";
    public const string RaftMessage = "raft_message";
    public const string RaftSnapshotChunk = "raft_snapshot_chunk";
    public const string RaftSnapshotAck = "raft_snapshot_ack";
}
