using System.Net;
using System.Net.Http.Headers;
using System.Security.Cryptography;
using System.Text.Json;

namespace WindowsAxon.Mesh.Central;

/// <summary>One file in the central Hub file store.</summary>
public sealed record HubFileInfo(string Id,
                                 string FileName,
                                 long SizeBytes,
                                 string Sha256,
                                 string UploadedBy,
                                 DateTimeOffset UploadedUtc);

public sealed record HubFileDownloadResult(HubFileInfo File, string SavedPath);

/// <summary>Uploads, lists, downloads, and deletes files in the central Hub file store over the Hub HTTP port.</summary>
public sealed class HubFileClient
{
    private const int BufferBytes = 1024 * 1024;

    private readonly HttpClient _http;
    private readonly Uri _filesUri;
    private readonly string? _token;
    private readonly string _nodeName;

    /// <param name="http">A client without a timeout, because a transfer of a large file can take hours.</param>
    /// <param name="hubUrl">The ws:// or wss:// Hub URL from the App settings.</param>
    public HubFileClient(HttpClient http, Uri hubUrl, string? token, string nodeName)
    {
        ArgumentNullException.ThrowIfNull(http);
        ArgumentNullException.ThrowIfNull(hubUrl);
        ArgumentException.ThrowIfNullOrWhiteSpace(nodeName);

        _http = http;
        _filesUri = new UriBuilder(hubUrl)
        {
            Scheme = hubUrl.Scheme == "wss" ? Uri.UriSchemeHttps : Uri.UriSchemeHttp,
            Path = "/api/files",
            Query = "",
            Port = hubUrl.Port,
        }.Uri;
        _token = string.IsNullOrWhiteSpace(token) ? null : token.Trim();
        _nodeName = nodeName;
    }

    public async Task<HubFileInfo> UploadAsync(string sourcePath,
                                               Action<long, long>? onProgress = null,
                                               CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(sourcePath);

        var fullPath = Path.GetFullPath(sourcePath);
        var info = new FileInfo(fullPath);

        if (!info.Exists)
        {
            throw new FileNotFoundException($"File not found: '{fullPath}'.", fullPath);
        }

        var query = $"?name={Uri.EscapeDataString(info.Name)}&node={Uri.EscapeDataString(_nodeName)}";
        using var content = new FileUploadContent(fullPath, info.Length, onProgress);
        using var request = CreateRequest(HttpMethod.Put, new Uri(_filesUri.AbsoluteUri + query));
        request.Content = content;
        using var response = await _http.SendAsync(request, cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);

        var stored = await ReadJsonAsync<HubFileInfo>(response, cancellationToken);

        if (!string.Equals(stored.Sha256, content.Sha256, StringComparison.OrdinalIgnoreCase))
        {
            throw new InvalidDataException($"The Hub stored file '{stored.Id}' with SHA-256 {stored.Sha256}, "
                                           + $"but the local file has {content.Sha256}.");
        }

        return stored;
    }

    public async Task<IReadOnlyList<HubFileInfo>> ListAsync(CancellationToken cancellationToken = default)
    {
        using var request = CreateRequest(HttpMethod.Get, _filesUri);
        using var response = await _http.SendAsync(request, cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);

        return (await ReadJsonAsync<HubFileList>(response, cancellationToken)).Files;
    }

    /// <summary>Permanently deletes a file from the Hub file store for every node and returns its details.</summary>
    public async Task<HubFileInfo> DeleteAsync(string fileId, CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(fileId);

        var fileUri = new Uri($"{_filesUri.AbsoluteUri}/{Uri.EscapeDataString(fileId.Trim().ToLowerInvariant())}");
        using var request = CreateRequest(HttpMethod.Delete, fileUri);
        using var response = await _http.SendAsync(request, cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);

        return await ReadJsonAsync<HubFileInfo>(response, cancellationToken);
    }

    /// <summary>
    /// Downloads a file into <paramref name="destinationFolder"/> and never overwrites an existing file.
    /// An interrupted download leaves a .part file that the next call with the same id and folder resumes.
    /// </summary>
    public async Task<HubFileDownloadResult> DownloadAsync(string fileId,
                                                           string? destinationFolder = null,
                                                           Action<long, long>? onProgress = null,
                                                           CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(fileId);

        var file = await FindAsync(fileId.Trim(), cancellationToken);
        var folder = ResolveFolder(destinationFolder);
        Directory.CreateDirectory(folder);

        var partPath = Path.Combine(folder, $".hub-{file.Id}.part");
        var existing = File.Exists(partPath) ? new FileInfo(partPath).Length : 0;

        if (existing > file.SizeBytes)
        {
            File.Delete(partPath);
            existing = 0;
        }

        DiskSpace.EnsureFree(folder, file.SizeBytes - existing);

        using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        long downloaded;

        await using (var output = new FileStream(partPath,
                                                 FileMode.OpenOrCreate,
                                                 FileAccess.ReadWrite,
                                                 FileShare.None,
                                                 BufferBytes,
                                                 useAsync: true))
        {
            await HashExistingAsync(output, existing, hasher, cancellationToken);

            if (output.Length < file.SizeBytes)
            {
                await ReceiveAsync(file, output, hasher, onProgress, cancellationToken);
            }

            downloaded = output.Length;
        }

        if (downloaded != file.SizeBytes)
        {
            File.Delete(partPath);

            throw new InvalidDataException($"The download of '{file.FileName}' has {downloaded:N0} bytes, "
                                           + $"but the Hub file has {file.SizeBytes:N0} bytes.");
        }

        var sha256 = Convert.ToHexStringLower(hasher.GetHashAndReset());

        if (!string.Equals(sha256, file.Sha256, StringComparison.OrdinalIgnoreCase))
        {
            File.Delete(partPath);

            throw new InvalidDataException($"The download of '{file.FileName}' has SHA-256 {sha256}, "
                                           + $"but the Hub file has {file.Sha256}.");
        }

        var fileName = FileTransferService.SanitizeFileName(file.FileName);
        var savedPath = FileTransferService.ReserveUniqueDestinationPath(folder, fileName);
        File.Move(partPath, savedPath);

        return new HubFileDownloadResult(file, savedPath);
    }

    private async Task<HubFileInfo> FindAsync(string id, CancellationToken cancellationToken)
    {
        var files = await ListAsync(cancellationToken);

        return files.FirstOrDefault(f => string.Equals(f.Id, id, StringComparison.OrdinalIgnoreCase))
            ?? throw new FileNotFoundException($"The Hub file store has no file with id '{id}'.");
    }

    private static string ResolveFolder(string? destinationFolder)
    {
        if (string.IsNullOrWhiteSpace(destinationFolder))
        {
            return FileTransferService.DefaultReceiveFolder;
        }

        if (!Path.IsPathFullyQualified(destinationFolder))
        {
            throw new ArgumentException($"'{destinationFolder}' is not an absolute folder path.",
                                        nameof(destinationFolder));
        }

        return Path.GetFullPath(destinationFolder);
    }

    /// <summary>Appends the rest of the file to <paramref name="output"/>, which holds the received bytes.</summary>
    private async Task ReceiveAsync(HubFileInfo file,
                                    FileStream output,
                                    IncrementalHash hasher,
                                    Action<long, long>? onProgress,
                                    CancellationToken cancellationToken)
    {
        var fileUri = new Uri($"{_filesUri.AbsoluteUri}/{Uri.EscapeDataString(file.Id)}");
        using var request = CreateRequest(HttpMethod.Get, fileUri);

        if (output.Length > 0)
        {
            request.Headers.Range = new RangeHeaderValue(output.Length, null);
        }

        using var response = await _http.SendAsync(request,
                                                   HttpCompletionOption.ResponseHeadersRead,
                                                   cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);

        if (output.Length > 0 && response.StatusCode != HttpStatusCode.PartialContent)
        {
            // The Hub sent the whole file, so start over.
            hasher.GetHashAndReset();
            output.SetLength(0);
        }

        await using var input = await response.Content.ReadAsStreamAsync(cancellationToken);
        var buffer = new byte[BufferBytes];
        var received = output.Length;
        int read;

        while ((read = await input.ReadAsync(buffer, cancellationToken)) > 0)
        {
            received += read;

            if (received > file.SizeBytes)
            {
                throw new InvalidDataException($"The Hub sent more than {file.SizeBytes:N0} bytes "
                                               + $"for '{file.FileName}'.");
            }

            hasher.AppendData(buffer, 0, read);
            await output.WriteAsync(buffer.AsMemory(0, read), cancellationToken);
            onProgress?.Invoke(received, file.SizeBytes);
        }

        await output.FlushAsync(cancellationToken);
    }

    private static async Task HashExistingAsync(FileStream output,
                                                long length,
                                                IncrementalHash hasher,
                                                CancellationToken cancellationToken)
    {
        var buffer = new byte[BufferBytes];
        long hashed = 0;
        output.Position = 0;

        while (hashed < length)
        {
            var count = (int)Math.Min(buffer.Length, length - hashed);
            var read = await output.ReadAsync(buffer.AsMemory(0, count), cancellationToken);

            if (read == 0)
            {
                break;
            }

            hasher.AppendData(buffer, 0, read);
            hashed += read;
        }

        output.SetLength(hashed);
        output.Position = hashed;
    }

    private HttpRequestMessage CreateRequest(HttpMethod method, Uri uri)
    {
        var request = new HttpRequestMessage(method, uri);

        if (_token is not null)
        {
            request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", _token);
        }

        return request;
    }

    private static async Task EnsureSuccessAsync(HttpResponseMessage response, CancellationToken cancellationToken)
    {
        if (response.IsSuccessStatusCode)
        {
            return;
        }

        var body = await response.Content.ReadAsStringAsync(cancellationToken);
        var detail = TryReadError(body) is { } error ? $": {error}" : "";
        var message = $"The Hub file store returned {(int)response.StatusCode} {response.ReasonPhrase}{detail}";

        throw new HttpRequestException(message, null, response.StatusCode);
    }

    private static string? TryReadError(string body)
    {
        try
        {
            using var json = JsonDocument.Parse(body);

            return json.RootElement.ValueKind == JsonValueKind.Object
                   && json.RootElement.TryGetProperty("error", out var error)
                ? error.GetString()
                : null;
        }
        catch (JsonException)
        {
            // An error page that is not JSON still gives the status code.
            return null;
        }
    }

    private static async Task<T> ReadJsonAsync<T>(HttpResponseMessage response, CancellationToken cancellationToken)
    {
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken);

        return await JsonSerializer.DeserializeAsync<T>(stream, MeshEnvelope.JsonOptions, cancellationToken)
            ?? throw new InvalidDataException("The Hub file store returned an empty response.");
    }

    private sealed record HubFileList(IReadOnlyList<HubFileInfo> Files);

    /// <summary>Streams a file as the request body and hashes it on the way out.</summary>
    private sealed class FileUploadContent(string path, long length, Action<long, long>? onProgress) : HttpContent
    {
        public string Sha256 { get; private set; } = "";

        protected override Task SerializeToStreamAsync(Stream stream, TransportContext? context) =>
            SerializeToStreamAsync(stream, context, CancellationToken.None);

        protected override async Task SerializeToStreamAsync(Stream stream,
                                                             TransportContext? context,
                                                             CancellationToken cancellationToken)
        {
            using var hasher = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
            await using var input = new FileStream(path,
                                                   FileMode.Open,
                                                   FileAccess.Read,
                                                   FileShare.Read,
                                                   BufferBytes,
                                                   useAsync: true);
            var buffer = new byte[BufferBytes];
            long sent = 0;

            while (sent < length)
            {
                var count = (int)Math.Min(buffer.Length, length - sent);
                var read = await input.ReadAsync(buffer.AsMemory(0, count), cancellationToken);

                if (read == 0)
                {
                    throw new IOException($"The file '{path}' became shorter during the upload.");
                }

                hasher.AppendData(buffer, 0, read);
                await stream.WriteAsync(buffer.AsMemory(0, read), cancellationToken);
                sent += read;
                onProgress?.Invoke(sent, length);
            }

            Sha256 = Convert.ToHexStringLower(hasher.GetHashAndReset());
        }

        protected override bool TryComputeLength(out long contentLength)
        {
            contentLength = length;

            return true;
        }
    }
}
