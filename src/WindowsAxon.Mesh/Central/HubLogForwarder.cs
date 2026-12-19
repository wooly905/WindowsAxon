using System.Text;
using System.Text.Json;

namespace WindowsAxon.Mesh.Central;

/// <summary>
/// Spools node log records to disk and uploads them to the hub in batches.
/// A record leaves the spool only after the hub acknowledges it, so records survive hub outages and restarts.
/// Batches are small and paced, so a large backlog after a reconnect does not crowd out task messages.
/// </summary>
public sealed class HubLogForwarder : IDisposable
{
    public const int MaxBatchRecords = 200;
    public const int MaxBatchBytes = 256 * 1024;
    public const int MaxRecordDataBytes = 256 * 1024;
    public const long MaxSpoolBytes = 50L * 1024 * 1024;
    private const int TruncatedPreviewChars = 16 * 1024;
    private static readonly TimeSpan DefaultAckTimeout = TimeSpan.FromSeconds(30);
    private static readonly TimeSpan BatchInterval = TimeSpan.FromMilliseconds(500);

    private readonly string _folder;
    private readonly string _outboxPath;
    private readonly string _statePath;
    private readonly TimeSpan _ackTimeout;
    private readonly Lock _lock = new();
    private readonly List<PendingRecord> _pending = [];
    private readonly SemaphoreSlim _signal = new(0, 1);
    private bool _loaded;
    private bool _stateSaved;
    private string _streamId = "";
    private long _lastSeq;
    private long _lastAckedSeq;
    private long _spoolBytes;
    private long _dropped;
    private TaskCompletionSource? _ackWaiter;

    public HubLogForwarder(string folder, TimeSpan? ackTimeout = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(folder);

        _folder = folder;
        _outboxPath = Path.Combine(folder, "outbox.jsonl");
        _statePath = Path.Combine(folder, "state.json");
        _ackTimeout = ackTimeout ?? DefaultAckTimeout;
    }

    /// <summary>Records that wait for a hub acknowledgement.</summary>
    public int PendingCount
    {
        get
        {
            lock (_lock)
            {
                EnsureLoaded();

                return _pending.Count;
            }
        }
    }

    /// <summary>Records dropped because the spool was full or could not be written.</summary>
    public long DroppedCount => Interlocked.Read(ref _dropped);

    /// <summary>Adds a record to the spool. Spool failures do not throw, so logging cannot break the caller.</summary>
    public void Enqueue(string kind, string level, object data, DateTimeOffset? time = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(kind);
        ArgumentException.ThrowIfNullOrWhiteSpace(level);
        ArgumentNullException.ThrowIfNull(data);

        try
        {
            var element = ToBoundedElement(data);

            lock (_lock)
            {
                EnsureLoaded();
                var record = new HubLogRecord(_lastSeq + 1, time ?? DateTimeOffset.Now, kind, level, element);
                var line = JsonSerializer.Serialize(record, HubLogJson.Options) + "\n";
                var bytes = Encoding.UTF8.GetByteCount(line);

                if (_spoolBytes + bytes > MaxSpoolBytes)
                {
                    Interlocked.Increment(ref _dropped);

                    return;
                }

                // The stream id must be on disk before its records, or a restart discards them.
                if (!_stateSaved)
                {
                    SaveState();
                }

                File.AppendAllText(_outboxPath, line);
                _lastSeq = record.Seq;
                _spoolBytes += bytes;
                _pending.Add(new PendingRecord(record, bytes));

                if (_signal.CurrentCount == 0)
                {
                    _signal.Release();
                }
            }
        }
        catch (Exception ex) when (ex is IOException
                                       or UnauthorizedAccessException
                                       or NotSupportedException
                                       or JsonException
                                       or ObjectDisposedException)
        {
            Interlocked.Increment(ref _dropped);
        }
    }

    /// <summary>Removes every record up to <paramref name="lastSeq"/> from the spool.</summary>
    public void Acknowledge(string streamId, long lastSeq)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(streamId);

        TaskCompletionSource? waiter;

        lock (_lock)
        {
            EnsureLoaded();

            if (!string.Equals(streamId, _streamId, StringComparison.Ordinal))
            {
                return;
            }

            var removed = _pending.RemoveAll(p => p.Record.Seq <= lastSeq);

            if (removed > 0)
            {
                _lastAckedSeq = Math.Max(_lastAckedSeq, lastSeq);
                _spoolBytes = _pending.Sum(p => (long)p.Bytes);
                try
                {
                    SaveState();
                    RewriteOutbox();
                }
                catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
                {
                    // The in-memory spool stays correct, and the hub drops records that a restart sends again.
                    _stateSaved = false;
                }
            }

            waiter = _ackWaiter;
        }

        waiter?.TrySetResult();
    }

    /// <summary>Uploads spooled records until <paramref name="cancellationToken"/> is cancelled.</summary>
    public async Task RunAsync(Func<LogBatchPayload, CancellationToken, Task> send, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(send);

        while (!cancellationToken.IsCancellationRequested)
        {
            LogBatchPayload? batch;
            var waiter = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

            lock (_lock)
            {
                EnsureLoaded();
                batch = TakeBatch();
                _ackWaiter = batch is null ? null : waiter;
            }

            if (batch is null)
            {
                await _signal.WaitAsync(cancellationToken);
                continue;
            }

            await send(batch, cancellationToken);
            try
            {
                await waiter.Task.WaitAsync(_ackTimeout, cancellationToken);
            }
            catch (TimeoutException)
            {
                // No acknowledgement arrived. The next pass sends the same records again.
                continue;
            }

            await Task.Delay(BatchInterval, cancellationToken);
        }
    }

    public void Dispose() => _signal.Dispose();

    private LogBatchPayload? TakeBatch()
    {
        if (_pending.Count == 0)
        {
            return null;
        }

        var records = new List<HubLogRecord>();
        var bytes = 0;

        foreach (var pending in _pending)
        {
            if (records.Count == MaxBatchRecords || (records.Count > 0 && bytes + pending.Bytes > MaxBatchBytes))
            {
                break;
            }

            records.Add(pending.Record);
            bytes += pending.Bytes;
        }

        return new LogBatchPayload(_streamId, records);
    }

    private static JsonElement ToBoundedElement(object data)
    {
        var element = data as JsonElement? ?? JsonSerializer.SerializeToElement(data, HubLogJson.Options);
        var raw = element.GetRawText();

        if (Encoding.UTF8.GetByteCount(raw) <= MaxRecordDataBytes)
        {
            return element;
        }

        return JsonSerializer.SerializeToElement(new
                                                 {
                                                     truncated = true,
                                                     originalLength = raw.Length,
                                                     preview = raw[..Math.Min(raw.Length, TruncatedPreviewChars)],
                                                 },
                                                 HubLogJson.Options);
    }

    private void EnsureLoaded()
    {
        if (_loaded)
        {
            return;
        }

        _loaded = true;
        try
        {
            LoadSpool();
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            // An unreadable spool starts a new stream; the hub treats it as new records.
            _streamId = "";
            _pending.Clear();
        }

        if (string.IsNullOrEmpty(_streamId))
        {
            _streamId = Guid.NewGuid().ToString("N");
            _lastAckedSeq = 0;
            _pending.Clear();
            _stateSaved = false;
        }

        _spoolBytes = _pending.Sum(p => (long)p.Bytes);
        _lastSeq = _pending.Count > 0 ? Math.Max(_lastAckedSeq, _pending[^1].Record.Seq) : _lastAckedSeq;
    }

    private void LoadSpool()
    {
        if (!File.Exists(_statePath)
            || JsonSerializer.Deserialize<SpoolState>(File.ReadAllText(_statePath), HubLogJson.Options) is not { } state
            || string.IsNullOrWhiteSpace(state.StreamId))
        {
            return;
        }

        _streamId = state.StreamId;
        _lastAckedSeq = state.LastAckedSeq;
        _stateSaved = true;

        if (!File.Exists(_outboxPath))
        {
            return;
        }

        foreach (var line in File.ReadLines(_outboxPath))
        {
            if (HubLogJson.TryParseLine<HubLogRecord>(line) is { } record && record.Seq > _lastAckedSeq)
            {
                _pending.Add(new PendingRecord(record, Encoding.UTF8.GetByteCount(line) + 1));
            }
        }
    }

    private void SaveState()
    {
        Directory.CreateDirectory(_folder);
        File.WriteAllText(_statePath,
                          JsonSerializer.Serialize(new SpoolState(_streamId, _lastAckedSeq), HubLogJson.Options));
        _stateSaved = true;
    }

    private void RewriteOutbox()
    {
        var temporaryPath = _outboxPath + ".tmp";
        var builder = new StringBuilder();

        foreach (var pending in _pending)
        {
            builder.Append(JsonSerializer.Serialize(pending.Record, HubLogJson.Options)).Append('\n');
        }

        File.WriteAllText(temporaryPath, builder.ToString());
        File.Move(temporaryPath, _outboxPath, overwrite: true);
    }

    private sealed record PendingRecord(HubLogRecord Record, int Bytes);

    private sealed record SpoolState(string StreamId, long LastAckedSeq);
}
