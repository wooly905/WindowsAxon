using System.Diagnostics.CodeAnalysis;
using System.Security.Cryptography;
using System.Text.Json;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.Hub;

/// <summary>
/// Stores files that nodes upload as {root}\{id}\data and {root}\{id}\meta.json.
/// An upload goes to {root}\.staging\{id} first and moves into place only after both files are on disk.
/// </summary>
public sealed class HubFileStore
{
    private const string DataFileName = "data";
    private const string MetaFileName = "meta.json";
    private const string StagingFolderName = ".staging";
    private const int BufferBytes = 1024 * 1024;

    private int _activeUploads;

    public HubFileStore(string root)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(root);

        Root = Path.GetFullPath(root);
        Directory.CreateDirectory(Root);

        // An upload that stopped with the previous Hub process left only a staging folder.
        if (Directory.Exists(StagingRoot))
        {
            Directory.Delete(StagingRoot, recursive: true);
        }
    }

    public string Root { get; }

    /// <summary>True when no upload is being written.</summary>
    public bool IsIdle => Volatile.Read(ref _activeUploads) == 0;

    private string StagingRoot => Path.Combine(Root, StagingFolderName);

    public async Task<HubFileInfo> SaveAsync(string fileName,
                                             string uploadedBy,
                                             long length,
                                             Stream content,
                                             CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(fileName);
        ArgumentException.ThrowIfNullOrWhiteSpace(uploadedBy);
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        ArgumentNullException.ThrowIfNull(content);

        var id = Guid.NewGuid().ToString("N");
        var staging = Path.Combine(StagingRoot, id);
        Interlocked.Increment(ref _activeUploads);

        try
        {
            Directory.CreateDirectory(staging);
            DiskSpace.EnsureFree(staging, length);

            var sha256 = await WriteDataAsync(Path.Combine(staging, DataFileName), length, content, cancellationToken);
            var info = new HubFileInfo(id,
                                       FileTransferService.SanitizeFileName(fileName),
                                       length,
                                       sha256,
                                       uploadedBy.Trim(),
                                       DateTimeOffset.UtcNow);

            await using (var meta = new FileStream(Path.Combine(staging, MetaFileName),
                                                   FileMode.CreateNew,
                                                   FileAccess.Write))
            {
                await JsonSerializer.SerializeAsync(meta, info, MeshEnvelope.JsonOptions, cancellationToken);
                meta.Flush(flushToDisk: true);
            }

            Directory.Move(staging, Path.Combine(Root, id));

            return info;
        }
        catch
        {
            DeleteFolderQuietly(staging);

            throw;
        }
        finally
        {
            Interlocked.Decrement(ref _activeUploads);
        }
    }

    /// <summary>Returns the stored files, newest first.</summary>
    public IReadOnlyList<HubFileInfo> List()
    {
        var files = new List<HubFileInfo>();

        foreach (var folder in Directory.EnumerateDirectories(Root))
        {
            if (TryGet(Path.GetFileName(folder), out var info, out _))
            {
                files.Add(info);
            }
        }

        return [.. files.OrderByDescending(f => f.UploadedUtc)];
    }

    public bool TryGet(string id, [NotNullWhen(true)] out HubFileInfo? info, out string dataPath)
    {
        ArgumentNullException.ThrowIfNull(id);

        info = null;
        dataPath = "";

        if (id.Length != 32 || !id.All(char.IsAsciiHexDigitLower))
        {
            return false;
        }

        var folder = Path.Combine(Root, id);
        var data = Path.Combine(folder, DataFileName);
        var stored = ReadMeta(Path.Combine(folder, MetaFileName));

        if (stored is null || stored.Id != id || !File.Exists(data))
        {
            return false;
        }

        info = stored;
        dataPath = data;

        return true;
    }

    /// <summary>
    /// Permanently deletes a stored file. Returns false when no file has <paramref name="id"/>.
    /// Throws <see cref="HubFileInUseException"/> when the file is being downloaded, and then keeps the file.
    /// </summary>
    public bool Delete(string id, [NotNullWhen(true)] out HubFileInfo? info)
    {
        if (!TryGet(id, out info, out var dataPath))
        {
            return false;
        }

        // A download holds the data file open without FileShare.Delete, so this fails before anything is removed.
        // After the data file is gone, TryGet no longer finds the id even if the folder stays.
        try
        {
            File.Delete(dataPath);
        }
        catch (IOException ex)
        {
            throw new HubFileInUseException(info, ex);
        }

        DeleteFolderQuietly(Path.GetDirectoryName(dataPath)!);

        return true;
    }

    /// <summary>Writes exactly <paramref name="length"/> bytes to disk and returns their SHA-256.</summary>
    private static async Task<string> WriteDataAsync(string path,
                                                     long length,
                                                     Stream content,
                                                     CancellationToken cancellationToken)
    {
        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        await using var output = new FileStream(path,
                                                FileMode.CreateNew,
                                                FileAccess.Write,
                                                FileShare.None,
                                                BufferBytes,
                                                useAsync: true);
        var buffer = new byte[BufferBytes];
        long received = 0;
        int read;

        while ((read = await content.ReadAsync(buffer, cancellationToken)) > 0)
        {
            received += read;

            if (received > length)
            {
                throw new InvalidDataException("The upload is longer than its declared length.");
            }

            hasher.AppendData(buffer, 0, read);
            await output.WriteAsync(buffer.AsMemory(0, read), cancellationToken);
        }

        if (received != length)
        {
            throw new InvalidDataException($"The upload ended after {received:N0} of {length:N0} bytes.");
        }

        await output.FlushAsync(cancellationToken);
        output.Flush(flushToDisk: true);

        return Convert.ToHexStringLower(hasher.GetHashAndReset());
    }

    private static HubFileInfo? ReadMeta(string path)
    {
        try
        {
            using var meta = File.OpenRead(path);

            return JsonSerializer.Deserialize<HubFileInfo>(meta, MeshEnvelope.JsonOptions);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            // A folder without readable metadata is not a stored file.
            return null;
        }
    }

    private static void DeleteFolderQuietly(string folder)
    {
        try
        {
            if (Directory.Exists(folder))
            {
                Directory.Delete(folder, recursive: true);
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // A locked leftover has no data file or sits in the staging root, so no reader treats it as a file.
        }
    }
}

/// <summary>A stored file is open for a download, so the Hub cannot delete it now.</summary>
public sealed class HubFileInUseException(HubFileInfo file, Exception innerException)
    : IOException($"'{file.FileName}' (id {file.Id}) is being downloaded by a node, so the Hub did not delete it. "
                  + "Try again after the download ends.",
                  innerException)
{
    public HubFileInfo File { get; } = file;
}
