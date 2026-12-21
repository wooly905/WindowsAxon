using System.Text.Json;
using System.Text.Json.Serialization;

namespace WindowsAxon.Mesh;

/// <summary>Recently seen mesh nodes, optionally kept in a JSON file.</summary>
public sealed class KnownNodeList
{
    internal static readonly TimeSpan Retention = TimeSpan.FromDays(10);
    internal static readonly TimeSpan PruneInterval = TimeSpan.FromHours(1);

    // Keep expiry records for the same window as chats shown by the desktop app.
    private static readonly TimeSpan ExpiryRecordRetention = TimeSpan.FromHours(8);

    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        WriteIndented = true,
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
    };

    private readonly string? _path;
    private readonly Action<string>? _onError;
    private readonly long _retryIntervalMs;
    private readonly TimeProvider _timeProvider;
    private readonly Lock _gate = new();
    private readonly SortedDictionary<string, DateTimeOffset> _lastSeen = new(StringComparer.OrdinalIgnoreCase);
    private readonly SortedDictionary<string, DateTimeOffset> _prunedAt = new(StringComparer.OrdinalIgnoreCase);

    private bool _loaded = true;
    private bool _dirty;
    private long _nextRetryTicks;

    /// <param name="path">The JSON file that keeps the list. Null keeps the list in memory only.</param>
    /// <param name="onError">Optional callback invoked when loading or saving the JSON file fails.</param>
    /// <param name="retryInterval">Delay between save retries on an unchanged list. Default 30 seconds.</param>
    /// <param name="timeProvider">Clock used for last-seen timestamps.</param>
    public KnownNodeList(string? path = null,
                         Action<string>? onError = null,
                         TimeSpan? retryInterval = null,
                         TimeProvider? timeProvider = null)
    {
        _path = string.IsNullOrWhiteSpace(path) ? null : Path.GetFullPath(path);
        _onError = onError;
        _retryIntervalMs = (long)(retryInterval ?? TimeSpan.FromSeconds(30)).TotalMilliseconds;
        _timeProvider = timeProvider ?? TimeProvider.System;

        if (_path is null || !File.Exists(_path))
        {
            return;
        }

        if (TryLoad() && _dirty)
        {
            Save();
        }
    }

    public IReadOnlyList<string> Names
    {
        get
        {
            lock (_gate)
            {
                return [.. _lastSeen.Keys];
            }
        }
    }

    /// <summary>Names recently removed by offline retention.</summary>
    public IReadOnlyList<string> ExpiredNames
    {
        get
        {
            lock (_gate)
            {
                var now = _timeProvider.GetUtcNow();

                return [.. _prunedAt.Where(node => !HasAgedOut(node.Value, now)).Select(node => node.Key)];
            }
        }
    }

    /// <summary>Adds names and persists on change or pending retry. Returns true when a name was added.</summary>
    public bool Add(IEnumerable<string> names)
    {
        ArgumentNullException.ThrowIfNull(names);
        lock (_gate)
        {
            var changed = UpdateNames(names, _timeProvider.GetUtcNow(), refreshExisting: false);
            SaveChanges(changed);

            return changed;
        }
    }

    internal void RecordPresence(string name)
    {
        lock (_gate)
        {
            var now = _timeProvider.GetUtcNow();
            var added = AddName(name, now);
            SaveChanges(added || UpdateNames([name], now, refreshExisting: true));
        }
    }

    /// <summary>Records when the supplied known nodes were last seen.</summary>
    public void Touch(IEnumerable<string> names)
    {
        ArgumentNullException.ThrowIfNull(names);
        lock (_gate)
        {
            SaveChanges(UpdateNames(names, _timeProvider.GetUtcNow(), refreshExisting: true));
        }
    }

    /// <summary>Refreshes online nodes and returns true when the known or expired names change.</summary>
    public bool Prune(TimeSpan maxAge, IEnumerable<string> online)
    {
        ArgumentOutOfRangeException.ThrowIfLessThan(maxAge, TimeSpan.Zero);
        ArgumentNullException.ThrowIfNull(online);
        lock (_gate)
        {
            var knownCount = _lastSeen.Count;
            var expiredCount = _prunedAt.Count;
            var loaded = _loaded || TryLoad();
            var now = _timeProvider.GetUtcNow();
            var refreshed = UpdateNames(online, now, refreshExisting: true);

            if (!loaded)
            {
                _dirty |= refreshed;
                _nextRetryTicks = Environment.TickCount64 + _retryIntervalMs;

                return false;
            }

            var expired = _lastSeen.Where(node => now - node.Value > maxAge).Select(node => node.Key).ToArray();
            var agedOut = _prunedAt.Where(node => HasAgedOut(node.Value, now)).Select(node => node.Key).ToArray();

            foreach (var name in agedOut)
            {
                _prunedAt.Remove(name);
            }

            foreach (var name in expired)
            {
                _lastSeen.Remove(name);
                _prunedAt.Add(name, now);
            }

            var removed = expired.Length > 0 || agedOut.Length > 0;
            SaveChanges(refreshed || removed);

            return removed || _lastSeen.Count != knownCount || _prunedAt.Count != expiredCount;
        }
    }

    /// <summary>Clears every saved node name and updates the file.</summary>
    public void Clear()
    {
        lock (_gate)
        {
            if (_lastSeen.Count == 0 && _prunedAt.Count == 0 && _loaded && !_dirty)
            {
                return;
            }

            _lastSeen.Clear();
            _prunedAt.Clear();
            _loaded = true;
            _dirty = true;
            Save();
        }
    }

    private bool AddName(string name, DateTimeOffset now)
    {
        if (!_lastSeen.TryAdd(name, now))
        {
            return false;
        }

        _prunedAt.Remove(name);

        return true;
    }

    private static bool HasAgedOut(DateTimeOffset prunedAt, DateTimeOffset now) =>
        now - prunedAt > ExpiryRecordRetention;

    private bool UpdateNames(IEnumerable<string> names, DateTimeOffset now, bool refreshExisting)
    {
        var changed = false;

        foreach (var name in names)
        {
            if (string.IsNullOrWhiteSpace(name))
            {
                continue;
            }

            var trimmed = name.Trim();

            if (!refreshExisting)
            {
                changed |= AddName(trimmed, now);
            }
            else if (_lastSeen.TryGetValue(trimmed, out var lastSeen) && now > lastSeen)
            {
                _lastSeen[trimmed] = now;
                changed = true;
            }
        }

        return changed;
    }

    private void SaveChanges(bool changed)
    {
        _dirty |= changed;

        if (changed || (_dirty && Environment.TickCount64 >= _nextRetryTicks))
        {
            Save();
        }
    }

    private bool TryLoad()
    {
        if (_path is null || !File.Exists(_path))
        {
            _loaded = true;

            return true;
        }

        try
        {
            var file = JsonSerializer.Deserialize<KnownNodeFile<JsonElement>>(File.ReadAllText(_path), JsonOptions);
            var now = _timeProvider.GetUtcNow();
            var legacy = false;
            var entries = new List<KnownNode>();

            foreach (var node in file?.Nodes ?? [])
            {
                if (node.ValueKind == JsonValueKind.String)
                {
                    entries.Add(new KnownNode(node.GetString(), now));
                    legacy = true;
                }
                else if (node.Deserialize<KnownNode>(JsonOptions) is { } entry)
                {
                    entries.Add(entry);
                }
            }

            foreach (var entry in entries)
            {
                if (!string.IsNullOrWhiteSpace(entry.Name))
                {
                    var name = entry.Name.Trim();

                    if (!_lastSeen.TryGetValue(name, out var lastSeen) || entry.LastSeenUtc > lastSeen)
                    {
                        _lastSeen[name] = entry.LastSeenUtc.ToUniversalTime();
                    }
                }
            }

            var legacyExpiredNames = file?.ExpiredNames ?? [];
            var legacyExpiryRecords = legacyExpiredNames.Select(name => new ExpiredNode(name, now));

            foreach (var record in (file?.ExpiredNodes ?? []).Concat(legacyExpiryRecords))
            {
                if (string.IsNullOrWhiteSpace(record.Name))
                {
                    continue;
                }

                var name = record.Name.Trim();

                if (!_lastSeen.ContainsKey(name))
                {
                    _prunedAt.TryAdd(name, record.PrunedAtUtc.ToUniversalTime());
                }
            }

            _loaded = true;
            _dirty |= legacy || legacyExpiredNames.Count > 0;

            return true;
        }
        catch (JsonException ex)
        {
            // A corrupt file starts empty; the next join rewrites it.
            _loaded = true;
            _onError?.Invoke($"Known node list '{_path}' is corrupt and will be reset: {ex.Message}");

            return true;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Keep existing file intact until it can be read, so a transient lock does not wipe saved nodes.
            _loaded = false;
            _onError?.Invoke($"Could not read known node list '{_path}': {ex.Message}");

            return false;
        }
    }

    private void Save()
    {
        if (_path is null)
        {
            _dirty = false;

            return;
        }

        if (!_loaded && !TryLoad())
        {
            _nextRetryTicks = Environment.TickCount64 + _retryIntervalMs;

            return;
        }

        var temp = $"{_path}.{Guid.NewGuid():N}.tmp";
        try
        {
            if (Path.GetDirectoryName(_path) is { Length: > 0 } directory)
            {
                Directory.CreateDirectory(directory);
            }

            var nodes = _lastSeen.Select(node => new KnownNode(node.Key, node.Value)).ToArray();
            var expiredNodes = _prunedAt.Select(node => new ExpiredNode(node.Key, node.Value)).ToArray();
            var file = new KnownNodeFile<KnownNode>(nodes, expiredNodes);
            File.WriteAllText(temp, JsonSerializer.Serialize(file, JsonOptions));
            File.Move(temp, _path, overwrite: true);
            _dirty = false;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Keep _dirty set so a later call retries saving.
            _nextRetryTicks = Environment.TickCount64 + _retryIntervalMs;
            _onError?.Invoke($"Could not save known node list '{_path}': {ex.Message}");
        }
        finally
        {
            TryDeleteTempFile(temp);
        }
    }

    private static void TryDeleteTempFile(string path)
    {
        try
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
        }
    }

    private sealed record KnownNodeFile<T>(
        IReadOnlyList<T> Nodes,
        IReadOnlyList<ExpiredNode>? ExpiredNodes = null,
        [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] IReadOnlyList<string>? ExpiredNames = null);

    private sealed record KnownNode(string? Name, [property: JsonRequired] DateTimeOffset LastSeenUtc);

    private sealed record ExpiredNode(string? Name, [property: JsonRequired] DateTimeOffset PrunedAtUtc);
}
