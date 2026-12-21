using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Mesh;

namespace WindowsAxon.App.MeshModes;

/// <summary>
/// The parts of the mesh that differ between Central Server and Peer-to-Peer mode.
/// Services that work on any <see cref="IMeshNode"/> (jobs, artifacts, file transfer, orchestration) are not here.
/// </summary>
internal interface IMeshModeProfile : IDisposable
{
    /// <summary>Computers that are online or within the offline retention window.</summary>
    IReadOnlyList<string> KnownPeers { get; }

    IReadOnlyList<string> ExpiredPeers { get; }

    IMeshNode CreateNode(MeshSettings mesh,
                         WindowsSecretStore secrets,
                         Func<IncomingRemoteTask, CancellationToken, Task<RemoteTaskResult>> incomingHandler,
                         PeerCapabilities capabilities);

    /// <summary>Forgets the node that <see cref="CreateNode"/> made. The caller disposes the node.</summary>
    void Stop();

    bool IsKnownPeerOnline(string peerName);

    /// <summary>Adds the agent tools that only this mode offers.</summary>
    void RegisterTools(ToolCatalog catalog, Action<string> reportToolStarted);

    /// <summary>Sends a log record to central storage, if this mode has one.</summary>
    void ForwardLog(string kind, string level, object data);
}
