using System.Text.Json;

namespace WindowsAxon.Mesh;

/// <summary>Names of every node that joined the mesh at least once, optionally kept in a JSON file.</summary>
public sealed class KnownNodeList
{
    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        WriteIndented = true,
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        PropertyNameCaseInsensitive = true,
    };

    private readonly string? _path;
    private readonly Action<string>? _onError;
    private readonly long _retryIntervalMs;
    private readonly Lock _gate = new();
    private readonly SortedSet<string> _names = new(StringComparer.OrdinalIgnoreCase);

    private bool _loaded = true;
    private bool _dirty;
    private long _nextRetryTicks;

    /// <param name="path">The JSON file that keeps the list. Null keeps the list in memory only.</param>
    /// <param name="onError">Optional callback invoked when loading or saving the JSON file fails.</param>
    /// <param name="retryInterval">The shortest time between retries of a failed save when no name was added. Default 30 seconds.</param>
    public KnownNodeList(string? path = null, Action<string>? onError = null, TimeSpan? retryInterval = null)
    {
        _path = string.IsNullOrWhiteSpace(path) ? null : Path.GetFullPath(path);
        _onError = onError;
        _retryIntervalMs = (long)(retryInterval ?? TimeSpan.FromSeconds(30)).TotalMilliseconds;

        if (_path is null || !File.Exists(_path))
        {
            return;
        }

        TryLoad();
    }

    public IReadOnlyList<string> Names
    {
        get
        {
            lock (_gate)
            {
                return [.. _names];
            }
        }
    }

    /// <summary>Adds names and persists on change or pending retry. Returns true when the list changed.</summary>
    public bool Add(IEnumerable<string> names)
    {
        ArgumentNullException.ThrowIfNull(names);
        lock (_gate)
        {
            var changed = false;

            foreach (var name in names)
            {
                if (!string.IsNullOrWhiteSpace(name))
                {
                    changed |= _names.Add(name.Trim());
                }
            }

            if (changed)
            {
                _dirty = true;
            }

            // A failed save retries on the next new name, or on any call after the retry interval.
            if (changed || (_dirty && Environment.TickCount64 >= _nextRetryTicks))
            {
                Save();
            }

            return changed;
        }
    }

    /// <summary>Clears every saved node name and updates the file.</summary>
    public void Clear()
    {
        lock (_gate)
        {
            if (_names.Count == 0 && _loaded && !_dirty)
            {
                return;
            }

            _names.Clear();
            _loaded = true;
            _dirty = true;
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
            var file = JsonSerializer.Deserialize<KnownNodeFile>(File.ReadAllText(_path), JsonOptions);

            foreach (var name in file?.Nodes ?? [])
            {
                if (!string.IsNullOrWhiteSpace(name))
                {
                    _names.Add(name.Trim());
                }
            }

            _loaded = true;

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

            File.WriteAllText(temp, JsonSerializer.Serialize(new KnownNodeFile([.. _names]), JsonOptions));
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

    private sealed record KnownNodeFile(IReadOnlyList<string> Nodes);
}
