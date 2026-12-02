using System.Security.Cryptography;
using System.Text.Json;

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
    private const int ChunkBytes = 256 * 1024;

    private readonly IMeshTransport _transport;
    private readonly string _receiveFolder;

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
                throw new IOException(remoteClose.Error ?? $"Peer '{targetNode}' failed to save '{safeName}'.");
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

        string targetFolder;
        try
        {
            targetFolder = ResolveTargetFolder(offer.DestinationPath);
            Directory.CreateDirectory(targetFolder);
            DiskSpace.EnsureFree(targetFolder, offer.FileSize);
        }
        catch (Exception ex) when (ex is ArgumentException or IOException or UnauthorizedAccessException or NotSupportedException)
        {
            await RejectAsync(incoming, safeName, offer.FileSize, ex.Message, cancellationToken);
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
            await stream.FailAsync(ex.Message, CancellationToken.None);
            RaiseFailure(incoming, safeName, offer.FileSize, ex.Message);
        }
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

    private static string ReserveUniqueDestinationPath(string folder, string fileName)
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

    private sealed record FileOfferMetadata(string FileName, long FileSize, string? DestinationPath = null);

    private sealed record FileSenderCloseMetadata(long BytesSent, string Sha256);

    private sealed record FileReceiverCloseMetadata(string SavedPath, long BytesReceived, string Sha256);
}
