using System.Buffers.Binary;
using System.Security.Cryptography;
using System.Text.Json;

namespace WindowsAxon.Mesh.PeerToPeer.Consensus;

public sealed record StoredRaftSnapshot(string ClusterId,
                                        long LastIncludedIndex,
                                        long LastIncludedTerm,
                                        LatestResultSnapshot Result,
                                        string? VoterId = null,
                                        string? VotersHash = null);

public sealed record RaftRecovery(RaftDurableState State,
                                  StoredRaftSnapshot? Snapshot);

public sealed class RaftFileStore
{
    private const int HeaderBytes = 36;
    private const int MaxRecordBytes = 8 * 1024 * 1024;
    private readonly string _clusterId;
    private readonly string? _voterId;
    private readonly string? _votersHash;
    private readonly string _walPath;
    private readonly string _snapshotPath;
    private RaftDurableState _lastState = EmptyState();

    public RaftFileStore(string folder,
                         string clusterId,
                         string? voterId = null,
                         string? votersHash = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(folder);
        ArgumentException.ThrowIfNullOrWhiteSpace(clusterId);
        Directory.CreateDirectory(folder);
        _clusterId = clusterId;
        _voterId = voterId;
        _votersHash = votersHash;
        _walPath = Path.Combine(folder, "raft.wal");
        _snapshotPath = Path.Combine(folder, "raft.snapshot");
    }

    public RaftRecovery Load()
    {
        var snapshots = new[] { _snapshotPath, _snapshotPath + ".bak" }
            .Select(ReadSnapshot)
            .Where(snapshot => snapshot is not null)
            .Cast<StoredRaftSnapshot>()
            .OrderByDescending(snapshot => snapshot.LastIncludedIndex)
            .ToArray();
        var journals = new[] { _walPath, _walPath + ".bak" }
            .Select(ReadJournal)
            .Where(state => state is not null)
            .Cast<RaftDurableState>()
            .OrderByDescending(state => state.CommitIndex)
            .ToArray();

        foreach (var journal in journals)
        {
            foreach (var snapshot in snapshots.Append(null))
            {
                if (TryCombine(journal, snapshot, out var recovered))
                {
                    _lastState = recovered.State;

                    return recovered;
                }
            }
        }

        if (journals.Length == 0 && snapshots.Length == 0)
        {
            if (!File.Exists(_walPath) && !File.Exists(_walPath + ".bak")
                && !File.Exists(_snapshotPath) && !File.Exists(_snapshotPath + ".bak"))
            {
                return new RaftRecovery(_lastState, null);
            }
        }

        throw new InvalidDataException("No consistent Raft snapshot and WAL pair could be recovered.");
    }

    public void Persist(RaftDurableState state)
    {
        ArgumentNullException.ThrowIfNull(state);

        if (SameState(_lastState, state))
        {
            return;
        }

        var record = CreateDelta(_lastState, state);
        using var file = new FileStream(_walPath, FileMode.OpenOrCreate, FileAccess.Write, FileShare.Read);
        var originalLength = file.Seek(0, SeekOrigin.End);

        try
        {
            WriteFrame(file, record);
            file.Flush(flushToDisk: true);
        }
        catch (IOException writeError)
        {
            try
            {
                file.SetLength(originalLength);
                file.Flush(flushToDisk: true);
            }
            catch (IOException rollbackError)
            {
                throw new InvalidDataException("Raft WAL write failed and could not be rolled back.",
                                               new AggregateException(writeError, rollbackError));
            }

            throw;
        }

        _lastState = state;
    }

    public void Compact(RaftCore core, LatestResultState result)
    {
        ArgumentNullException.ThrowIfNull(core);
        ArgumentNullException.ThrowIfNull(result);

        if (core.LastApplied <= core.GetDurableState().SnapshotIndex)
        {
            return;
        }

        var index = core.LastApplied;
        var snapshot = new StoredRaftSnapshot(_clusterId,
                                              index,
                                              core.GetTermAt(index),
                                              result.CreateSnapshot(),
                                              _voterId,
                                              _votersHash);
        var tempSnapshot = _snapshotPath + ".tmp";

        using (var file = new FileStream(tempSnapshot, FileMode.Create, FileAccess.Write, FileShare.None))
        {
            WriteFrame(file, snapshot);
            file.Flush(flushToDisk: true);
        }

        ReplaceFile(tempSnapshot, _snapshotPath);
        var compacted = core.Compact(index).State;
        var tempWal = _walPath + ".tmp";

        using (var file = new FileStream(tempWal, FileMode.Create, FileAccess.Write, FileShare.None))
        {
            WriteFrame(file, CreateDelta(EmptyState(), compacted));
            file.Flush(flushToDisk: true);
        }

        ReplaceFile(tempWal, _walPath);
        _lastState = compacted;
    }

    public byte[] ExportSnapshot()
    {
        if (!File.Exists(_snapshotPath))
        {
            throw new FileNotFoundException("No Raft snapshot is available.", _snapshotPath);
        }

        return File.ReadAllBytes(_snapshotPath);
    }

    public StoredRaftSnapshot ImportSnapshot(byte[] data)
    {
        ArgumentNullException.ThrowIfNull(data);
        using var input = new MemoryStream(data, writable: false);
        var payload = ReadFrame(input);

        if (payload is null || input.Position != input.Length)
        {
            throw new InvalidDataException("Invalid Raft snapshot frame.");
        }

        var snapshot = JsonSerializer.Deserialize<StoredRaftSnapshot>(payload);

        if (snapshot?.ClusterId != _clusterId
            || snapshot.VotersHash != _votersHash)
        {
            throw new InvalidDataException("Raft snapshot belongs to another voter configuration.");
        }

        snapshot = snapshot with { VoterId = _voterId };

        var temp = _snapshotPath + ".tmp";

        using (var file = new FileStream(temp, FileMode.Create, FileAccess.Write, FileShare.None))
        {
            WriteFrame(file, snapshot);
            file.Flush(flushToDisk: true);
        }

        ReplaceFile(temp, _snapshotPath);

        return snapshot;
    }

    private bool TryCombine(RaftDurableState journal, StoredRaftSnapshot? snapshot, out RaftRecovery recovered)
    {
        recovered = null!;

        if (snapshot is null)
        {
            if (journal.SnapshotIndex != 0)
            {
                return false;
            }

            recovered = new RaftRecovery(journal, null);

            return true;
        }

        if (journal.SnapshotIndex > snapshot.LastIncludedIndex)
        {
            return false;
        }

        if (journal.SnapshotIndex == snapshot.LastIncludedIndex)
        {
            if (journal.SnapshotTerm != snapshot.LastIncludedTerm)
            {
                return false;
            }

            recovered = new RaftRecovery(journal, snapshot);

            return true;
        }

        var entry = journal.Entries.FirstOrDefault(item => item.Index == snapshot.LastIncludedIndex);

        if (entry is not null && entry.Term != snapshot.LastIncludedTerm)
        {
            return false;
        }

        recovered = new RaftRecovery(journal with
        {
            SnapshotIndex = snapshot.LastIncludedIndex,
            SnapshotTerm = snapshot.LastIncludedTerm,
            CommitIndex = Math.Max(journal.CommitIndex, snapshot.LastIncludedIndex),
            Entries = entry is null
                ? []
                : journal.Entries.Where(item => item.Index > snapshot.LastIncludedIndex).ToArray(),
        }, snapshot);

        return true;
    }

    private StoredRaftSnapshot? ReadSnapshot(string path)
    {
        if (!File.Exists(path))
        {
            return null;
        }

        using var file = File.OpenRead(path);
        var payload = ReadFrame(file);

        if (payload is null)
        {
            return null;
        }

        var snapshot = JsonSerializer.Deserialize<StoredRaftSnapshot>(payload);

        if (snapshot is not null
            && (snapshot.ClusterId != _clusterId
                || snapshot.VoterId != _voterId
                || snapshot.VotersHash != _votersHash))
        {
            throw new InvalidDataException("Raft snapshot belongs to another voter configuration.");
        }

        return snapshot;
    }

    private RaftDurableState? ReadJournal(string path)
    {
        if (!File.Exists(path))
        {
            return null;
        }

        var state = EmptyState();
        var readAny = false;
        using var file = new FileStream(path, FileMode.Open, FileAccess.ReadWrite, FileShare.Read);
        var validLength = 0L;

        while (ReadFrame(file) is { } payload)
        {
            var record = JsonSerializer.Deserialize<RaftWalRecord>(payload);

            if (record is null)
            {
                break;
            }

            if (record.ClusterId != _clusterId
                || record.VoterId != _voterId
                || record.VotersHash != _votersHash)
            {
                throw new InvalidDataException("Raft WAL belongs to another voter configuration.");
            }

            var entries = state.Entries.Where(entry => entry.Index > record.SnapshotIndex
                                                       && entry.Index < record.TruncateFrom)
                .Concat(record.Entries)
                .ToArray();
            state = new RaftDurableState(record.Term,
                                         record.VotedFor,
                                         record.CommitIndex,
                                         record.SnapshotIndex,
                                         record.SnapshotTerm,
                                         entries);
            readAny = true;
            validLength = file.Position;
        }

        if (path == _walPath && validLength < file.Length)
        {
            file.SetLength(validLength);
            file.Flush(flushToDisk: true);
        }

        return readAny ? state : null;
    }

    private RaftWalRecord CreateDelta(RaftDurableState previous, RaftDurableState next)
    {
        var changedIndex = next.SnapshotIndex + 1;

        foreach (var entry in next.Entries)
        {
            var old = previous.Entries.FirstOrDefault(item => item.Index == entry.Index);

            if (old != entry)
            {
                break;
            }

            changedIndex = entry.Index + 1;
        }

        return new RaftWalRecord(_clusterId,
                                 next.Term,
                                 next.VotedFor,
                                 next.CommitIndex,
                                 next.SnapshotIndex,
                                 next.SnapshotTerm,
                                 changedIndex,
                                 next.Entries.Where(entry => entry.Index >= changedIndex).ToArray(),
                                 _voterId,
                                 _votersHash);
    }

    private static bool SameState(RaftDurableState first, RaftDurableState second) =>
        first.Term == second.Term
        && first.VotedFor == second.VotedFor
        && first.CommitIndex == second.CommitIndex
        && first.SnapshotIndex == second.SnapshotIndex
        && first.SnapshotTerm == second.SnapshotTerm
        && first.Entries.SequenceEqual(second.Entries);

    private static void WriteFrame<T>(Stream stream, T value)
    {
        var payload = JsonSerializer.SerializeToUtf8Bytes(value);

        if (payload.Length > MaxRecordBytes)
        {
            throw new InvalidDataException("Raft WAL record exceeds its size limit.");
        }

        Span<byte> header = stackalloc byte[HeaderBytes];
        BinaryPrimitives.WriteInt32LittleEndian(header, payload.Length);
        SHA256.HashData(payload, header[4..]);
        stream.Write(header);
        stream.Write(payload);
    }

    private static byte[]? ReadFrame(Stream stream)
    {
        Span<byte> header = stackalloc byte[HeaderBytes];
        var bytesRead = stream.ReadAtLeast(header, HeaderBytes, throwOnEndOfStream: false);

        if (bytesRead != HeaderBytes)
        {
            return null;
        }

        var length = BinaryPrimitives.ReadInt32LittleEndian(header);

        if (length <= 0 || length > MaxRecordBytes)
        {
            return null;
        }

        var payload = new byte[length];
        bytesRead = stream.ReadAtLeast(payload, length, throwOnEndOfStream: false);

        if (bytesRead != length || !SHA256.HashData(payload).AsSpan().SequenceEqual(header[4..]))
        {
            return null;
        }

        return payload;
    }

    private static void ReplaceFile(string source, string destination)
    {
        if (File.Exists(destination))
        {
            File.Replace(source, destination, destination + ".bak");
        }
        else
        {
            File.Move(source, destination);
        }
    }

    private static RaftDurableState EmptyState() => new(0, null, 0, 0, 0, []);

    private sealed record RaftWalRecord(string ClusterId,
                                        long Term,
                                        string? VotedFor,
                                        long CommitIndex,
                                        long SnapshotIndex,
                                        long SnapshotTerm,
                                        long TruncateFrom,
                                        IReadOnlyList<RaftLogEntry> Entries,
                                        string? VoterId,
                                        string? VotersHash);
}
