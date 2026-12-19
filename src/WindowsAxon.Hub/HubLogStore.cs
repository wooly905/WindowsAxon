using System.Collections.Concurrent;
using System.Globalization;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.Hub;

/// <summary>One node log record as the hub stores it.</summary>
public sealed record StoredLogRecord(string Node,
                                     string StreamId,
                                     long Seq,
                                     DateTimeOffset Time,
                                     DateTimeOffset ReceivedUtc,
                                     string Kind,
                                     string Level,
                                     JsonElement Data);

public sealed record HubLogQuery(string? Node = null,
                                 string? Kind = null,
                                 string? Level = null,
                                 string? Text = null,
                                 DateTimeOffset? From = null,
                                 DateTimeOffset? To = null,
                                 int Limit = HubLogQuery.DefaultLimit)
{
    public const int DefaultLimit = 200;
    public const int MaxLimit = 1000;
}

/// <summary>
/// Stores node logs as {root}\{node}\yyyyMMdd.jsonl (UTC dates).
/// It drops records that a node sends again, both on write and on read.
/// </summary>
public sealed class HubLogStore
{
    private const string FileDateFormat = "yyyyMMdd";
    private const string StateFileName = "state.json";
    private static readonly HashSet<string> ReservedDeviceNames = new(StringComparer.OrdinalIgnoreCase)
    {
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    };

    private readonly ConcurrentDictionary<string, NodeLogState> _states = new(StringComparer.OrdinalIgnoreCase);

    public HubLogStore(string root, int retentionDays = 30)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(root);
        ArgumentOutOfRangeException.ThrowIfNegativeOrZero(retentionDays);

        Root = Path.GetFullPath(root);
        RetentionDays = retentionDays;
    }

    public string Root { get; }

    public int RetentionDays { get; }

    /// <summary>Writes the new records of a batch and returns the acknowledgement for the node.</summary>
    public LogAckPayload Append(string nodeName, LogBatchPayload batch)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(nodeName);
        ArgumentNullException.ThrowIfNull(batch);

        var state = _states.GetOrAdd(nodeName, LoadState);

        lock (state)
        {
            // A new stream id means the node spool was reset, so its sequence starts again.
            if (!string.Equals(state.StreamId, batch.StreamId, StringComparison.Ordinal))
            {
                state.StreamId = batch.StreamId;
                state.LastSeq = 0;
            }

            var fresh = batch.Records.Where(r => r.Seq > state.LastSeq).OrderBy(r => r.Seq).ToList();
            var folder = NodeFolder(nodeName);
            var receivedUtc = DateTimeOffset.UtcNow;
            var index = 0;

            if (fresh.Count > 0)
            {
                Directory.CreateDirectory(folder);
            }

            while (index < fresh.Count)
            {
                var day = fresh[index].Time.UtcDateTime.Date;
                var lines = new StringBuilder();

                while (index < fresh.Count && fresh[index].Time.UtcDateTime.Date == day)
                {
                    var record = fresh[index];
                    var stored = new StoredLogRecord(nodeName,
                                                     batch.StreamId,
                                                     record.Seq,
                                                     record.Time,
                                                     receivedUtc,
                                                     record.Kind,
                                                     record.Level,
                                                     record.Data);
                    lines.Append(JsonSerializer.Serialize(stored, HubLogJson.Options)).Append('\n');
                    index++;
                }

                AppendShared(DayFilePath(folder, day), lines.ToString());

                // Save progress per file, so a later failure does not store these records twice.
                state.LastSeq = fresh[index - 1].Seq;
                SaveState(folder, nodeName, state);
            }

            return new LogAckPayload(batch.StreamId, state.LastSeq);
        }
    }

    /// <summary>Nodes that sent at least one record.</summary>
    public IReadOnlyList<string> Nodes()
    {
        if (!Directory.Exists(Root))
        {
            return [];
        }

        var nodes = new List<string>();

        foreach (var folder in Directory.EnumerateDirectories(Root))
        {
            if (ReadStateFile(folder) is { } state)
            {
                nodes.Add(state.Node);
            }
        }

        return [.. nodes.Order(StringComparer.OrdinalIgnoreCase)];
    }

    /// <summary>Returns matching records, newest first.</summary>
    public IReadOnlyList<StoredLogRecord> Query(HubLogQuery query)
    {
        ArgumentNullException.ThrowIfNull(query);

        if (!Directory.Exists(Root))
        {
            return [];
        }

        var limit = Math.Clamp(query.Limit, 1, HubLogQuery.MaxLimit);
        var fromDate = query.From?.UtcDateTime.Date;
        var toDate = query.To?.UtcDateTime.Date;
        var folders = string.IsNullOrWhiteSpace(query.Node)
            ? Directory.EnumerateDirectories(Root)
            : [NodeFolder(query.Node.Trim())];
        var filesByDate = folders
            .Where(Directory.Exists)
            .SelectMany(folder => Directory.EnumerateFiles(folder, "*.jsonl"))
            .Select(path => (Path: path, Date: ParseFileDate(path)))
            .Where(f => f.Date is not null
                        && (fromDate is null || f.Date >= fromDate)
                        && (toDate is null || f.Date <= toDate))
            .GroupBy(f => f.Date!.Value)
            .OrderByDescending(g => g.Key);
        var results = new List<StoredLogRecord>();
        // An interrupted write can leave a record in a file twice; show it once.
        var seen = new HashSet<(string Node, string StreamId, long Seq)>();

        foreach (var day in filesByDate)
        {
            foreach (var file in day)
            {
                results.AddRange(ReadRecords(file.Path).Where(r => Matches(r, query)
                                                                   && seen.Add((r.Node, r.StreamId, r.Seq))));
            }

            // Older days hold only older records, so stop once this day fills the page.
            if (results.Count >= limit)
            {
                break;
            }
        }

        return [.. results.OrderByDescending(r => r.Time).ThenByDescending(r => r.Seq).Take(limit)];
    }

    /// <summary>Deletes log files older than the retention period and returns how many it deleted.</summary>
    public int DeleteExpired(DateTimeOffset now)
    {
        if (!Directory.Exists(Root))
        {
            return 0;
        }

        var oldestKept = now.UtcDateTime.Date.AddDays(-RetentionDays);
        var deleted = 0;

        foreach (var file in Directory.EnumerateFiles(Root, "*.jsonl", SearchOption.AllDirectories))
        {
            if (ParseFileDate(file) is { } date && date < oldestKept)
            {
                File.Delete(file);
                deleted++;
            }
        }

        return deleted;
    }

    private static bool Matches(StoredLogRecord record, HubLogQuery query)
    {
        if (!string.IsNullOrWhiteSpace(query.Kind)
            && !string.Equals(record.Kind, query.Kind, StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        if (!string.IsNullOrWhiteSpace(query.Level)
            && !string.Equals(record.Level, query.Level, StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        if (query.From is { } from && record.Time < from)
        {
            return false;
        }

        if (query.To is { } to && record.Time > to)
        {
            return false;
        }

        return string.IsNullOrWhiteSpace(query.Text) || HubLogJson.ContainsText(record.Data, query.Text);
    }

    private static List<StoredLogRecord> ReadRecords(string path)
    {
        // Share write access, so a query does not block a node upload into the same file.
        using var stream = new FileStream(path,
                                          FileMode.Open,
                                          FileAccess.Read,
                                          FileShare.ReadWrite | FileShare.Delete);
        using var reader = new StreamReader(stream, Encoding.UTF8);
        var records = new List<StoredLogRecord>();

        while (reader.ReadLine() is { } line)
        {
            if (HubLogJson.TryParseLine<StoredLogRecord>(line) is { } record)
            {
                records.Add(record);
            }
        }

        return records;
    }

    private static void AppendShared(string path, string text)
    {
        using var stream = new FileStream(path,
                                          FileMode.Append,
                                          FileAccess.Write,
                                          FileShare.ReadWrite | FileShare.Delete);
        using var writer = new StreamWriter(stream, new UTF8Encoding(encoderShouldEmitUTF8Identifier: false));
        writer.Write(text);
    }

    private static string DayFilePath(string folder, DateTime day) =>
        Path.Combine(folder, $"{day.ToString(FileDateFormat, CultureInfo.InvariantCulture)}.jsonl");

    private static DateTime? ParseFileDate(string path) =>
        DateTime.TryParseExact(Path.GetFileNameWithoutExtension(path),
                               FileDateFormat,
                               CultureInfo.InvariantCulture,
                               DateTimeStyles.None,
                               out var date)
            ? date
            : null;

    private NodeLogState LoadState(string nodeName)
    {
        var file = ReadStateFile(NodeFolder(nodeName));

        return new NodeLogState { StreamId = file?.StreamId ?? "", LastSeq = file?.LastSeq ?? 0 };
    }

    private static void SaveState(string folder, string nodeName, NodeLogState state)
    {
        var json = JsonSerializer.Serialize(new NodeStateFile(nodeName, state.StreamId, state.LastSeq),
                                            HubLogJson.Options);
        File.WriteAllText(Path.Combine(folder, StateFileName), json);
    }

    private static NodeStateFile? ReadStateFile(string folder)
    {
        var path = Path.Combine(folder, StateFileName);

        if (!File.Exists(path))
        {
            return null;
        }

        // A damaged state file only resets duplicate detection for that node.
        return HubLogJson.TryParseLine<NodeStateFile>(File.ReadAllText(path));
    }

    private string NodeFolder(string nodeName) => Path.Combine(Root, FolderName(nodeName));

    /// <summary>
    /// Returns the node name when it is a safe folder name.
    /// Otherwise it replaces unsafe characters and adds a hash of the name, so two node names never share a folder.
    /// </summary>
    private static string FolderName(string nodeName)
    {
        var invalid = Path.GetInvalidFileNameChars();
        var safe = new string([.. nodeName.Select(c => invalid.Contains(c) ? '_' : c)]).Trim().TrimEnd('.');
        var stem = safe.Split('.')[0];

        if (safe.Length > 0 && safe == nodeName && !ReservedDeviceNames.Contains(stem))
        {
            return safe;
        }

        // Node names are case-insensitive, so hash one casing.
        var hash = SHA256.HashData(Encoding.UTF8.GetBytes(nodeName.ToUpperInvariant()));

        return $"{(safe.Length == 0 ? "_" : safe)}-{Convert.ToHexStringLower(hash)[..8]}";
    }

    private sealed class NodeLogState
    {
        public string StreamId { get; set; } = "";

        public long LastSeq { get; set; }
    }

    private sealed record NodeStateFile(string Node, string StreamId, long LastSeq);
}
