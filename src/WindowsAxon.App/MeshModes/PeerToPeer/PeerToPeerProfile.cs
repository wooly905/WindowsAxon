using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.PeerToPeer;

namespace WindowsAxon.App.MeshModes.PeerToPeer;

/// <summary>Peer-to-Peer mode: LAN discovery and encrypted direct connections, joined by a shared pair key.</summary>
internal sealed class PeerToPeerProfile(string knownPeersPath, Action<string> onKnownPeersError) : IMeshModeProfile
{
    private readonly KnownNodeList _knownPeers = new(knownPeersPath, onKnownPeersError);
    private PeerMeshNode? _node;

    /// <summary>The local list of peers seen on the LAN, kept while the node is stopped.</summary>
    public IReadOnlyList<string> KnownPeers => _knownPeers.Names;

    public IReadOnlyList<string> ExpiredPeers => _knownPeers.ExpiredNames;

    public IMeshNode CreateNode(MeshSettings mesh,
                                WindowsSecretStore secrets,
                                Func<IncomingRemoteTask, CancellationToken, Task<RemoteTaskResult>> incomingHandler,
                                PeerCapabilities capabilities)
    {
        var pairKey = secrets.Read(mesh.PairKey![MeshSettings.CredentialPrefix.Length..]);

        if (string.IsNullOrWhiteSpace(pairKey))
        {
            throw new InvalidOperationException("The saved pair key is empty. Open Network settings to re-enter it.");
        }

        _node = new PeerMeshNode(mesh.EffectiveNodeName,
                                 pairKey,
                                 incomingHandler,
                                 capabilities: capabilities,
                                 nodeId: mesh.Consensus?.VoterId,
                                 knownPeers: _knownPeers);

        return _node;
    }

    public void Stop() => _node = null;

    public bool IsKnownPeerOnline(string peerName) => _node?.IsPeerOnline(peerName) == true;

    /// <summary>Peer-to-Peer mode has no tools beyond the shared mesh tools.</summary>
    public void RegisterTools(ToolCatalog catalog, Action<string> reportToolStarted)
    {
    }

    /// <summary>Peer-to-Peer mode has no central log store; logs stay on each computer.</summary>
    public void ForwardLog(string kind, string level, object data)
    {
    }

    /// <summary>Forgets every known peer, for example after the pair key changes.</summary>
    public void ClearKnownPeers() => _knownPeers.Clear();

    public void Dispose()
    {
    }
}
