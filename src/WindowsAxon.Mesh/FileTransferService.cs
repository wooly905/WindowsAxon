using System.Collections.Concurrent;
using System.Runtime.ExceptionServices;
using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.Win32.SafeHandles;

namespace WindowsAxon.Mesh;

public sealed record FileTransferResult(string TargetNode,
                                        string FileName,
                                        long BytesTransferred,
                                        string SavedPath,
                                        string Sha256,
                                        string TraceId);

public sealed record ReceivedFileInfo(string CallerNode,
                                      string FileName,
                                      long SizeBytes,
                                      string SavedPath,
                                      string Sha256,
                                      string TraceId);

public sealed record FileReceiveFailure(string CallerNode,
                                        string FileName,
                                        long SizeBytes,
                                        string Error,
                                        string TraceId);

/// <summary>Pluggable peer-to-peer / hub-relayed file transfer service built on IMeshTransport streams.</summary>
public sealed class FileTransferService
{
    public const string TransferTopic = MeshServiceNames.FileTransfer;
    public const int ParallelSegments = 8;
    private const int ChunkBytes = 256 * 1024;
    private const int MaxSegments = 16;
    private const long MinSegmentedFileBytes = 16L * 1024 * 1024;

    private readonly IMeshTransport _transport;
    private readonly string _receiveFolder;
    private readonly ConcurrentDictionary<string, IncomingSegmentedFile> _segmentedFiles = new();

    public FileTransferService(IMeshTransport transport,
                               string? receiveFolder = null)
    {
        ArgumentNullException.ThrowIfNull(transport);

        _transport = transport;
        _receiveFolder = string.IsNullOrWhiteSpace(receiveFolder) ? DefaultReceiveFolder : Path.GetFullPath(receiveFolder);

        _transport.RegisterStreamHandler(TransferTopic, HandleIncomingFileAsync);
    }

    public static string DefaultReceiveFolder =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads", "WindowsAxon");

    public string ReceiveFolder => _receiveFolder;

    public event Action<ReceivedFileInfo>? FileReceived;

    /// <summary>An incoming file was rejected or failed before it was saved.</summary>
    public event Action<FileReceiveFailure>? FileReceiveFailed;

    public async Task<FileTransferResult> SendFileAsync(string targetNode,
                                                        string sourcePath,
                                                        string? destinationPath = null,
                                                        MeshCallContext? context = null,
                                                        Action<long, long>? onProgress = null,
                                                        CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(targetNode);
        ArgumentException.ThrowIfNullOrWhiteSpace(sourcePath);

        var fullPath = Path.GetFullPath(sourcePath);
        var info = new FileInfo(fullPath);
        if (!info.Exists)
        {
            throw new FileNotFoundException($"File not found: '{fullPath}'.", fullPath);
        }

        var safeName = SanitizeFileName(info.Name);
        var destination = string.IsNullOrWhiteSpace(destinationPath) ? null : destinationPath.Trim();

        if (info.Length >= MinSegmentedFileBytes && PeerHasService(targetNode, MeshServiceNames.FileTransferSegments))
        {
            return await SendSegmentedAsync(targetNode,
                                            fullPath,
                                            info.Length,
                                            safeName,
                                            destination,
                                            context,
                                            onProgress,
                                            cancellationToken);
        }

        var openMeta = JsonSerializer.SerializeToElement(new FileOfferMetadata(safeName, info.Length, destination),
                                                         MeshEnvelope.JsonOptions);

        await using var stream = await _transport.OpenStreamAsync(targetNode, TransferTopic, openMeta, context, cancellationToken);
        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        long sent = 0;

        try
        {
            await using var input = new FileStream(fullPath, FileMode.Open, FileAccess.Read, FileShare.Read, ChunkBytes, useAsync: true);
            var buffer = new byte[ChunkBytes];
            while (true)
            {
                var read = await input.ReadAsync(buffer, cancellationToken);
                if (read == 0)
                {
                    break;
                }

                hasher.AppendData(buffer, 0, read);
                await stream.WriteChunkAsync(buffer.AsMemory(0, read), cancellationToken);
                sent += read;
                onProgress?.Invoke(sent, info.Length);
            }

            var sha256 = Convert.ToHexStringLower(hasher.GetHashAndReset());
            var closeMeta = JsonSerializer.SerializeToElement(new FileSenderCloseMetadata(sent, sha256), MeshEnvelope.JsonOptions);
            var remoteClose = await stream.CompleteWriteAsync(closeMeta, cancellationToken);
            if (!remoteClose.Success)
            {
                throw new IOException(!string.IsNullOrWhiteSpace(remoteClose.Error)
                                          ? remoteClose.Error
                                          : $"Peer '{targetNode}' failed to save '{safeName}'.");
            }

            var receipt = remoteClose.Metadata.Deserialize<FileReceiverCloseMetadata>(MeshEnvelope.JsonOptions);
            return new FileTransferResult(targetNode,
                                          safeName,
                                          sent,
                                          receipt?.SavedPath ?? safeName,
                                          sha256,
                                          stream.Context.TraceId);
        }
        catch (Exception ex)
        {
            await stream.FailAsync(ex.Message, CancellationToken.None);
            throw;
        }
    }

    private bool PeerHasService(string node, string service) =>
        _transport.PeerInfos.Any(p => (string.Equals(p.DisplayName, node, StringComparison.OrdinalIgnoreCase)
                                       || string.Equals(p.NodeId, node, StringComparison.Ordinal))
                                      && p.Capabilities.Services.Contains(service, StringComparer.OrdinalIgnoreCase));

    /// <summary>Sends the file as segments over parallel streams; the receiver writes each at its offset.</summary>
    private async Task<FileTransferResult> SendSegmentedAsync(string targetNode,
                                                              string fullPath,
                                                              long fileSize,
                                                              string safeName,
                                                              string? destination,
                                                              MeshCallContext? context,
                                                              Action<long, long>? onProgress,
                                                              CancellationToken cancellationToken)
    {
        var transferId = Guid.NewGuid().ToString("N");
        var segments = PlanSegments(fileSize, ParallelSegments);
        var streams = new IMeshStream?[segments.Count];
        using var abort = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        Exception? firstError = null;
        var progressGate = new Lock();
        long sent = 0;

        // The first real failure stops every segment; later cancellations are only its echo.
        async Task<T> RunSegmentAsync<T>(Func<Task<T>> work)
        {
            try
            {
                return await work();
            }
            catch (Exception ex)
            {
                if (ex is not OperationCanceledException || !abort.IsCancellationRequested)
                {
                    Interlocked.CompareExchange(ref firstError, ex, null);
                }

                await abort.CancelAsync();
                throw;
            }
        }

        void Report(long bytes)
        {
            lock (progressGate)
            {
                sent += bytes;
                onProgress?.Invoke(sent, fileSize);
            }
        }

        async Task<IMeshStream> OpenSegmentAsync(FileSegment segment)
        {
            var offer = new FileOfferMetadata(safeName,
                                              fileSize,
                                              destination,
                                              transferId,
                                              segment.Index,
                                              segments.Count,
                                              segment.Offset,
                                              segment.Length);
            var meta = JsonSerializer.SerializeToElement(offer, MeshEnvelope.JsonOptions);
            var stream = await _transport.OpenStreamAsync(targetNode, TransferTopic, meta, context, abort.Token);
            streams[segment.Index] = stream;

            return stream;
        }

        Task<FileReceiverCloseMetadata?> SendOneAsync(FileSegment segment) =>
            SendSegmentAsync(streams[segment.Index]!, fullPath, segment, Report, abort.Token);

        try
        {
            await Task.WhenAll(segments.Select(segment => RunSegmentAsync(() => OpenSegmentAsync(segment))));

            var receipts = await Task.WhenAll(segments.Select(segment => RunSegmentAsync(() => SendOneAsync(segment))));

            var final = receipts.FirstOrDefault(r => !string.IsNullOrEmpty(r?.SavedPath))
                ?? throw new IOException($"Peer '{targetNode}' did not report where it saved '{safeName}'.");

            return new FileTransferResult(targetNode,
                                          safeName,
                                          fileSize,
                                          final.SavedPath,
                                          final.Sha256,
                                          streams[0]!.Context.TraceId);
        }
        catch (Exception ex)
        {
            var cause = firstError ?? ex;

            foreach (var stream in streams)
            {
                if (stream is not null)
                {
                    await stream.FailAsync(Describe(cause), CancellationToken.None);
                }
            }

            if (!ReferenceEquals(cause, ex))
            {
                ExceptionDispatchInfo.Throw(cause);
            }

            throw;
        }
        finally
        {
            foreach (var stream in streams)
            {
                if (stream is not null)
                {
                    await stream.DisposeAsync();
                }
            }
        }
    }

    private static async Task<FileReceiverCloseMetadata?> SendSegmentAsync(IMeshStream stream,
                                                                           string fullPath,
                                                                           FileSegment segment,
                                                                           Action<long> report,
                                                                           CancellationToken cancellationToken)
    {
        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        await using var input = new FileStream(fullPath,
                                               FileMode.Open,
                                               FileAccess.Read,
                                               FileShare.Read,
                                               ChunkBytes,
                                               useAsync: true);
        input.Position = segment.Offset;
        var buffer = new byte[ChunkBytes];
        var remaining = segment.Length;

        while (remaining > 0)
        {
            var size = (int)Math.Min(ChunkBytes, remaining);
            var read = await input.ReadAsync(buffer.AsMemory(0, size), cancellationToken);

            if (read == 0)
            {
                throw new IOException($"'{fullPath}' became shorter while it was being sent.");
            }

            hasher.AppendData(buffer, 0, read);
            await stream.WriteChunkAsync(buffer.AsMemory(0, read), cancellationToken);
            remaining -= read;
            report(read);
        }

        var segmentSha = Convert.ToHexStringLower(hasher.GetHashAndReset());
        var senderClose = new FileSenderCloseMetadata(segment.Length, segmentSha);
        var closeMeta = JsonSerializer.SerializeToElement(senderClose, MeshEnvelope.JsonOptions);
        var remoteClose = await stream.CompleteWriteAsync(closeMeta, cancellationToken);

        if (!remoteClose.Success)
        {
            throw new IOException(!string.IsNullOrWhiteSpace(remoteClose.Error)
                                      ? remoteClose.Error
                                      : $"Peer '{stream.RemoteNode}' failed to save segment {segment.Index}.");
        }

        return remoteClose.Metadata.Deserialize<FileReceiverCloseMetadata>(MeshEnvelope.JsonOptions);
    }

    /// <summary>Splits a file into up to <paramref name="count"/> chunk-aligned segments.</summary>
    private static List<FileSegment> PlanSegments(long fileSize, int count)
    {
        var perSegment = (fileSize + count - 1) / count;
        perSegment = (perSegment + ChunkBytes - 1) / ChunkBytes * ChunkBytes;
        var segments = new List<FileSegment>(count);

        for (long offset = 0; offset < fileSize; offset += perSegment)
        {
            segments.Add(new FileSegment(segments.Count, offset, Math.Min(perSegment, fileSize - offset)));
        }

        return segments;
    }

    private async Task HandleIncomingFileAsync(IncomingStream incoming, CancellationToken cancellationToken)
    {
        var offer = incoming.Metadata.Deserialize<FileOfferMetadata>(MeshEnvelope.JsonOptions);
        if (offer is null || string.IsNullOrWhiteSpace(offer.FileName))
        {
            await incoming.RejectAsync("Invalid file transfer offer.", cancellationToken);
            return;
        }

        var safeName = SanitizeFileName(offer.FileName);
        if (offer.FileSize < 0)
        {
            await RejectAsync(incoming, safeName, offer.FileSize, "Invalid file size.", cancellationToken);
            return;
        }

        if (!string.IsNullOrEmpty(offer.TransferId))
        {
            await HandleIncomingSegmentAsync(incoming, offer, safeName, cancellationToken);

            return;
        }

        string targetFolder;
        try
        {
            targetFolder = ResolveTargetFolder(offer.DestinationPath);
            Directory.CreateDirectory(targetFolder);
            DiskSpace.EnsureFree(targetFolder, offer.FileSize);
        }
        catch (Exception ex) when (ex is ArgumentException or IOException or UnauthorizedAccessException or NotSupportedException)
        {
            await RejectAsync(incoming, safeName, offer.FileSize, Describe(ex), cancellationToken);
            return;
        }


        await using var stream = await incoming.AcceptAsync(MeshEnvelope.EmptyObject, cancellationToken);
        var partPath = Path.Combine(targetFolder, $".{Guid.NewGuid():N}.part");
        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        long received = 0;

        try
        {
            await using (var output = new FileStream(partPath, FileMode.CreateNew, FileAccess.Write, FileShare.None, ChunkBytes, useAsync: true))
            {
                await foreach (var chunk in stream.ReadChunksAsync(cancellationToken))
                {
                    received += chunk.Length;
                    if (received > offer.FileSize)
                    {
                        throw new InvalidDataException("Incoming file exceeded declared size.");
                    }

                    hasher.AppendData(chunk);
                    await output.WriteAsync(chunk, cancellationToken);
                }
            }

            var senderClose = stream.RemoteCloseMetadata.Deserialize<FileSenderCloseMetadata>(MeshEnvelope.JsonOptions);
            var actualSha = Convert.ToHexStringLower(hasher.GetHashAndReset());
            if (received != offer.FileSize
                || senderClose is null
                || senderClose.BytesSent != received
                || !string.Equals(actualSha, senderClose.Sha256, StringComparison.OrdinalIgnoreCase))
            {
                throw new InvalidDataException("Incoming file failed size or SHA-256 integrity verification.");
            }

            var finalPath = ReserveUniqueDestinationPath(targetFolder, safeName);
            File.Move(partPath, finalPath, overwrite: false);

            var receipt = JsonSerializer.SerializeToElement(new FileReceiverCloseMetadata(finalPath, received, actualSha),
                                                            MeshEnvelope.JsonOptions);
            await stream.CompleteWriteAsync(receipt, cancellationToken);

            FileReceived?.Invoke(new ReceivedFileInfo(incoming.Context.CallerNode,
                                                      Path.GetFileName(finalPath),
                                                      received,
                                                      finalPath,
                                                      actualSha,
                                                      incoming.Context.TraceId));
        }
        catch (Exception ex)
        {
            TryDelete(partPath);
            await stream.FailAsync(Describe(ex), CancellationToken.None);
            RaiseFailure(incoming, safeName, offer.FileSize, Describe(ex));
        }
    }

    // Some exceptions carry an empty message; keep the type name so the log still shows a cause.
    private static string Describe(Exception ex) =>
        string.IsNullOrWhiteSpace(ex.Message) ? ex.GetType().FullName! : ex.Message;

    private async Task HandleIncomingSegmentAsync(IncomingStream incoming,
                                                  FileOfferMetadata offer,
                                                  string safeName,
                                                  CancellationToken cancellationToken)
    {
        if (offer.SegmentCount is < 1 or > MaxSegments
            || offer.SegmentIndex < 0
            || offer.SegmentIndex >= offer.SegmentCount
            || offer.SegmentOffset < 0
            || offer.SegmentLength <= 0
            || offer.SegmentOffset > offer.FileSize - offer.SegmentLength)
        {
            await incoming.RejectAsync("Invalid file segment offer.", cancellationToken);

            return;
        }

        var key = $"{incoming.Context.CallerNode}|{offer.TransferId}";
        var file = _segmentedFiles.GetOrAdd(key, _ => new IncomingSegmentedFile(offer.SegmentCount, offer.FileSize));

        if (file.SegmentCount != offer.SegmentCount
            || file.FileSize != offer.FileSize
            || !file.TryClaim(offer.SegmentIndex))
        {
            await incoming.RejectAsync("Invalid or duplicate file segment offer.", cancellationToken);

            return;
        }

        try
        {
            var error = file.Prepare(() => CreateSegmentedPartFile(offer));

            if (error is not null)
            {
                await incoming.RejectAsync(error, cancellationToken);

                if (file.TryMarkFailureReported())
                {
                    RaiseFailure(incoming, safeName, offer.FileSize, error);
                }

                return;
            }

            await using var stream = await incoming.AcceptAsync(MeshEnvelope.EmptyObject, cancellationToken);
            file.Attach(stream);
            try
            {
                await ReceiveSegmentAsync(incoming, stream, file, offer, safeName, cancellationToken);
            }
            catch (Exception ex)
            {
                var reason = Describe(ex);

                if (file.TryFail(reason, out var others))
                {
                    file.Dispose();
                    TryDelete(file.PartPath!);

                    foreach (var other in others)
                    {
                        await other.FailAsync(reason, CancellationToken.None);
                    }

                    RaiseFailure(incoming, safeName, offer.FileSize, reason);
                }

                await stream.FailAsync(reason, CancellationToken.None);
            }
        }
        finally
        {
            if (file.EndSegment())
            {
                // Every segment has ended, so nothing writes to the part file any more.
                file.Dispose();
                _segmentedFiles.TryRemove(KeyValuePair.Create(key, file));
            }
        }
    }

    private async Task ReceiveSegmentAsync(IncomingStream incoming,
                                           IMeshStream stream,
                                           IncomingSegmentedFile file,
                                           FileOfferMetadata offer,
                                           string safeName,
                                           CancellationToken cancellationToken)
    {
        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        long received = 0;

        await foreach (var chunk in stream.ReadChunksAsync(cancellationToken))
        {
            if (received + chunk.Length > offer.SegmentLength)
            {
                throw new InvalidDataException("Incoming file segment exceeded declared size.");
            }

            hasher.AppendData(chunk);
            await RandomAccess.WriteAsync(file.Handle!, chunk, offer.SegmentOffset + received, cancellationToken);
            received += chunk.Length;
        }

        var senderClose = stream.RemoteCloseMetadata.Deserialize<FileSenderCloseMetadata>(MeshEnvelope.JsonOptions);
        var actualSha = Convert.ToHexStringLower(hasher.GetHashAndReset());

        if (received != offer.SegmentLength
            || senderClose is null
            || senderClose.BytesSent != received
            || !string.Equals(actualSha, senderClose.Sha256, StringComparison.OrdinalIgnoreCase))
        {
            throw new InvalidDataException("Incoming file segment failed size or SHA-256 integrity verification.");
        }

        if (!file.CompleteSegment())
        {
            var partial = new FileReceiverCloseMetadata("", received, actualSha);
            await stream.CompleteWriteAsync(JsonSerializer.SerializeToElement(partial, MeshEnvelope.JsonOptions),
                                            cancellationToken);

            return;
        }

        // Last segment: close the file, hash all of it, and give it its final name.
        file.Dispose();
        var fileSha = await HashFileAsync(file.PartPath!, cancellationToken);
        var finalPath = ReserveUniqueDestinationPath(file.TargetFolder!, safeName);
        File.Move(file.PartPath!, finalPath, overwrite: false);

        var receipt = new FileReceiverCloseMetadata(finalPath, offer.FileSize, fileSha);
        await stream.CompleteWriteAsync(JsonSerializer.SerializeToElement(receipt, MeshEnvelope.JsonOptions),
                                        cancellationToken);
        FileReceived?.Invoke(new ReceivedFileInfo(incoming.Context.CallerNode,
                                                  Path.GetFileName(finalPath),
                                                  offer.FileSize,
                                                  finalPath,
                                                  fileSha,
                                                  incoming.Context.TraceId));
    }

    private (string Folder, string PartPath, SafeFileHandle Handle) CreateSegmentedPartFile(FileOfferMetadata offer)
    {
        var folder = ResolveTargetFolder(offer.DestinationPath);
        Directory.CreateDirectory(folder);
        DiskSpace.EnsureFree(folder, offer.FileSize);
        var partPath = Path.Combine(folder, $".{Guid.NewGuid():N}.part");
        var handle = File.OpenHandle(partPath,
                                     FileMode.CreateNew,
                                     FileAccess.Write,
                                     FileShare.None,
                                     FileOptions.Asynchronous,
                                     offer.FileSize);

        return (folder, partPath, handle);
    }

    private static async Task<string> HashFileAsync(string path, CancellationToken cancellationToken)
    {
        const int bufferBytes = 1024 * 1024;
        await using var input = new FileStream(path,
                                               FileMode.Open,
                                               FileAccess.Read,
                                               FileShare.Read,
                                               bufferBytes,
                                               useAsync: true);

        return Convert.ToHexStringLower(await SHA256.HashDataAsync(input, cancellationToken));
    }

    private async Task RejectAsync(IncomingStream incoming, string fileName, long size, string error, CancellationToken cancellationToken)
    {
        await incoming.RejectAsync(error, cancellationToken);
        RaiseFailure(incoming, fileName, size, error);
    }

    private void RaiseFailure(IncomingStream incoming, string fileName, long size, string error) =>
        FileReceiveFailed?.Invoke(new FileReceiveFailure(incoming.Context.CallerNode, fileName, size, error, incoming.Context.TraceId));

    public static string SanitizeFileName(string rawName)
    {
        var nameOnly = Path.GetFileName(rawName.Trim());
        if (string.IsNullOrWhiteSpace(nameOnly) || nameOnly is "." or "..")
        {
            return "received-file";
        }

        var invalid = Path.GetInvalidFileNameChars();
        var cleaned = new char[nameOnly.Length];
        for (var i = 0; i < nameOnly.Length; i++)
        {
            var ch = nameOnly[i];
            cleaned[i] = Array.IndexOf(invalid, ch) >= 0 || char.IsControl(ch) ? '_' : ch;
        }

        var result = new string(cleaned).Trim().TrimEnd('.');
        return string.IsNullOrWhiteSpace(result) ? "received-file" : result;
    }

    private string ResolveTargetFolder(string? destinationPath)
    {
        if (string.IsNullOrWhiteSpace(destinationPath))
        {
            return _receiveFolder;
        }

        if (!Path.IsPathFullyQualified(destinationPath))
        {
            throw new ArgumentException($"'{destinationPath}' is not an absolute folder path.");
        }

        return Path.GetFullPath(destinationPath);
    }

    internal static string ReserveUniqueDestinationPath(string folder, string fileName)
    {
        var candidate = Path.Combine(folder, fileName);
        if (!File.Exists(candidate))
        {
            return candidate;
        }

        var stem = Path.GetFileNameWithoutExtension(fileName);
        var ext = Path.GetExtension(fileName);
        for (var i = 1; i < 10_000; i++)
        {
            var numbered = Path.Combine(folder, $"{stem} ({i}){ext}");
            if (!File.Exists(numbered))
            {
                return numbered;
            }
        }

        return Path.Combine(folder, $"{stem}-{Guid.NewGuid():N}{ext}");
    }

    private static void TryDelete(string path)
    {
        try
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }

    /// <param name="TransferId">Set when the file comes as segments; each segment is its own stream.</param>
    private sealed record FileOfferMetadata(string FileName,
                                            long FileSize,
                                            string? DestinationPath = null,
                                            string? TransferId = null,
                                            int SegmentIndex = 0,
                                            int SegmentCount = 0,
                                            long SegmentOffset = 0,
                                            long SegmentLength = 0);

    private sealed record FileSegment(int Index, long Offset, long Length);

    /// <summary>Receive state shared by the segments of one file.</summary>
    private sealed class IncomingSegmentedFile(int segmentCount, long fileSize) : IDisposable
    {
        private readonly Lock _gate = new();
        private readonly bool[] _claimed = new bool[segmentCount];
        private readonly List<IMeshStream> _streams = [];
        private bool _prepared;
        private bool _failureReported;
        private int _completed;
        private int _ended;
        private string? _error;

        public int SegmentCount => segmentCount;

        public long FileSize => fileSize;

        public string? TargetFolder { get; private set; }

        public string? PartPath { get; private set; }

        public SafeFileHandle? Handle { get; private set; }

        public bool TryClaim(int index)
        {
            lock (_gate)
            {
                if (_claimed[index])
                {
                    return false;
                }

                _claimed[index] = true;

                return true;
            }
        }

        /// <summary>Creates the part file once; returns the transfer's error, if any.</summary>
        public string? Prepare(Func<(string Folder, string PartPath, SafeFileHandle Handle)> create)
        {
            lock (_gate)
            {
                if (!_prepared)
                {
                    _prepared = true;
                    try
                    {
                        (TargetFolder, PartPath, Handle) = create();
                    }
                    catch (Exception ex)
                    {
                        _error = Describe(ex);
                    }
                }

                return _error;
            }
        }

        public void Attach(IMeshStream stream)
        {
            lock (_gate)
            {
                _streams.Add(stream);
            }
        }

        /// <summary>Records a verified segment; returns true when it was the last one.</summary>
        public bool CompleteSegment()
        {
            lock (_gate)
            {
                if (_error is not null)
                {
                    throw new IOException(_error);
                }

                return ++_completed == segmentCount;
            }
        }

        /// <summary>Marks the transfer failed. Returns true, with the attached streams, on the first failure.</summary>
        public bool TryFail(string error, out IReadOnlyList<IMeshStream> streams)
        {
            lock (_gate)
            {
                streams = [.. _streams];

                if (_error is not null)
                {
                    return false;
                }

                _error = error;
                _failureReported = true;

                return true;
            }
        }

        public bool TryMarkFailureReported()
        {
            lock (_gate)
            {
                if (_failureReported)
                {
                    return false;
                }

                _failureReported = true;

                return true;
            }
        }

        /// <summary>Returns true when every segment has finished, so the state can be dropped.</summary>
        public bool EndSegment()
        {
            lock (_gate)
            {
                return ++_ended == segmentCount;
            }
        }

        /// <summary>Closes the part file. Safe to call more than once.</summary>
        public void Dispose() => Handle?.Dispose();
    }

    private sealed record FileSenderCloseMetadata(long BytesSent, string Sha256);

    private sealed record FileReceiverCloseMetadata(string SavedPath, long BytesReceived, string Sha256);
}
