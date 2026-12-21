using System.Text.Json;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.App.MeshModes.Central;

/// <summary>Central Server mode: one WebSocket connection to WindowsAxon.Hub, the Hub file store, and central logs.</summary>
internal sealed class CentralServerProfile(string hubOutboxFolder) : IMeshModeProfile
{
    private static readonly HttpClient HubHttp = new() { Timeout = TimeSpan.FromSeconds(10) };
    private static readonly HttpClient HubFileHttp = new() { Timeout = Timeout.InfiniteTimeSpan };

    // Spools audit entries, chat exchanges, and warnings for the hub while the node runs in central server mode.
    private readonly HubLogForwarder _hubLogs = new(hubOutboxFolder);
    private HubMeshNode? _node;
    private HubFileClient? _files;

    /// <summary>The hub's list of computers; empty while not connected.</summary>
    public IReadOnlyList<string> KnownPeers => _node?.KnownPeers ?? [];

    public IReadOnlyList<string> ExpiredPeers => _node?.ExpiredPeers ?? [];

    public IMeshNode CreateNode(MeshSettings mesh,
                                WindowsSecretStore secrets,
                                Func<IncomingRemoteTask, CancellationToken, Task<RemoteTaskResult>> incomingHandler,
                                PeerCapabilities capabilities)
    {
        var token = !string.IsNullOrEmpty(mesh.Token) && mesh.Token.StartsWith(MeshSettings.CredentialPrefix, StringComparison.Ordinal)
            ? secrets.Read(mesh.Token[MeshSettings.CredentialPrefix.Length..])
            : null;
        var hubUri = new Uri(mesh.HubUrl.Trim());
        _node = new HubMeshNode(hubUri,
                                mesh.EffectiveNodeName,
                                token,
                                incomingHandler,
                                capabilities,
                                hubLogs: _hubLogs);
        _files = new HubFileClient(HubFileHttp, hubUri, token, mesh.EffectiveNodeName);

        return _node;
    }

    public void Stop()
    {
        _node = null;
        _files = null;
    }

    /// <summary>The hub's online list already covers every connected peer, so no extra check is needed.</summary>
    public bool IsKnownPeerOnline(string peerName) => false;

    public void RegisterTools(ToolCatalog catalog, Action<string> reportToolStarted) =>
        ToolRegistration.Add(catalog, new HubFileTools(() => _files, reportToolStarted));

    public void ForwardLog(string kind, string level, object data) => _hubLogs.Enqueue(kind, level, data);

    /// <summary>Reads the hub product version from its /version endpoint; returns null when the hub does not answer.</summary>
    public static async Task<string?> GetHubVersionAsync(string? hubUrl, CancellationToken cancellationToken = default)
    {
        if (!Uri.TryCreate(hubUrl?.Trim(), UriKind.Absolute, out var hubUri))
        {
            return null;
        }

        var versionUri = new UriBuilder(hubUri)
        {
            Scheme = hubUri.Scheme == "wss" ? Uri.UriSchemeHttps : Uri.UriSchemeHttp,
            Path = "/version",
            Query = "",
            Port = hubUri.Port,
        }.Uri;

        try
        {
            using var response = await HubHttp.GetAsync(versionUri, cancellationToken);

            if (!response.IsSuccessStatusCode)
            {
                return null;
            }

            using var json = JsonDocument.Parse(await response.Content.ReadAsStringAsync(cancellationToken));

            return json.RootElement.TryGetProperty("version", out var version) ? version.GetString() : null;
        }
        catch (Exception ex) when (ex is HttpRequestException or TaskCanceledException or JsonException
                                       or InvalidOperationException)
        {
            return null;
        }
    }

    public void Dispose() => _hubLogs.Dispose();
}
