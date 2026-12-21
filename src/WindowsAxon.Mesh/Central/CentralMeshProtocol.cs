using System.Text.Json;

namespace WindowsAxon.Mesh.Central;

/// <summary>Optional hub features announced in <see cref="RegisteredPayload.Features"/>.</summary>
public static class MeshHubFeatures
{
    /// <summary>The hub relays binary stream chunks and accepts extra data-lane connections per node.</summary>
    public const string StreamLanes = "stream-lanes";

    /// <summary>The hub stores node logs sent to the hub.</summary>
    public const string CentralLogs = "central-logs";
}

public sealed record RegisterPayload(string NodeName,
                                     string? NodeId = null,
                                     PeerCapabilities? Capabilities = null);

/// <param name="KnownNodes">Nodes that are online or within the offline retention window.</param>
/// <param name="ExpiredNodes">Nodes removed by offline retention since their last join.</param>
public sealed record RegisteredPayload(string NodeName,
                                       IReadOnlyList<string> Peers,
                                       IReadOnlyList<PeerInfo>? PeerInfos = null,
                                       IReadOnlyList<string>? KnownNodes = null,
                                       IReadOnlyList<string>? Features = null,
                                       IReadOnlyList<string>? ExpiredNodes = null);

/// <summary>First message on an extra data-lane connection of an already registered node.</summary>
public sealed record LaneAttachPayload(string NodeName, string NodeId, int Lane);

/// <param name="KnownNodes">Nodes that are online or within the offline retention window.</param>
/// <param name="ExpiredNodes">Nodes removed by offline retention since their last join.</param>
public sealed record PeersUpdatedPayload(IReadOnlyList<string> Peers,
                                         IReadOnlyList<PeerInfo>? PeerInfos = null,
                                         IReadOnlyList<string>? KnownNodes = null,
                                         IReadOnlyList<string>? ExpiredNodes = null);

public sealed record ErrorPayload(string Code, string Message);

/// <summary>Kinds of node log records sent to the hub.</summary>
public static class HubLogKinds
{
    public const string Audit = "audit";
    public const string Chat = "chat";
    public const string Warning = "warning";
}

/// <summary>Severity levels of node log records sent to the hub.</summary>
public static class HubLogLevels
{
    public const string Info = "info";
    public const string Warning = "warning";
    public const string Error = "error";
}

/// <param name="Seq">Increases by one per record within <see cref="LogBatchPayload.StreamId"/>.</param>
public sealed record HubLogRecord(long Seq, DateTimeOffset Time, string Kind, string Level, JsonElement Data);

/// <param name="StreamId">Identifies the node's spool. A new id resets the hub's duplicate check.</param>
public sealed record LogBatchPayload(string StreamId, IReadOnlyList<HubLogRecord> Records);

public sealed record LogAckPayload(string StreamId, long LastSeq);
