namespace WindowsAxon.Mesh;

public sealed record RemoteTaskResult(RemoteRunStatus Status, string Text, int Steps)
{
    public bool StoppedByUser { get; init; }
}

public sealed record IncomingRemoteTask(string TaskId,
                                        string CallerNode,
                                        string Prompt,
                                        string ConversationId,
                                        bool ForceNewRequest,
                                        Action<string> ReportToolStarted,
                                        Func<TaskApprovalRequestPayload, CancellationToken, Task<RemoteApprovalAnswer>> RequestApprovalAsync);

public enum MeshConnectionState
{
    Disconnected,
    Connecting,
    Connected,
    Error,
}

/// <summary>Common contract for a distributed WindowsAxon node (central hub or LAN peer-to-peer).</summary>
public interface IMeshNode : IMeshTransport
{
    void Start();

    Task<RemoteTaskResult> RunRemoteTaskAsync(string targetNode,
                                              string prompt,
                                              string conversationId,
                                              bool forceNewRequest,
                                              Action<string> onToolStarted,
                                              Func<TaskApprovalRequestPayload, CancellationToken, Task<RemoteApprovalAnswer>> onApprovalRequested,
                                              CancellationToken cancellationToken);
}
