using WindowsAxon.Agent.Tools;
using WindowsAxon.Mesh;
using WindowsAxon.Mesh.Central;

namespace WindowsAxon.App.MeshModes.Central;

/// <summary>Agent tools for the central Hub file store. The App registers them only in Central Server mode.</summary>
internal sealed class HubFileTools(Func<HubFileClient?> getClient, Action<string> reportProgress)
{
    [Tool("hub_file_upload",
          "files",
          "Upload a local file of any size to the central Hub file store. Every computer on the Hub can list and download it. An upload with the name of a stored file keeps both files; each file has its own id.",
          RiskLevel.Change,
          timeoutSeconds: 86400,
          outbound: true)]
    public async Task<object> UploadAsync(string sourcePath, CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(sourcePath);

        var name = Path.GetFileName(sourcePath);

        return await RequireClient().UploadAsync(sourcePath,
                                                 Progress($"Uploading {name} to the Hub"),
                                                 cancellationToken);
    }

    [Tool("hub_file_list",
          "files",
          "List the files in the central Hub file store, newest first, with id, file name, size, SHA-256, uploading computer, and upload time.")]
    public async Task<object> ListAsync(CancellationToken cancellationToken = default)
    {
        var files = await RequireClient().ListAsync(cancellationToken);

        return new { Count = files.Count, Files = files };
    }

    [Tool("hub_file_download",
          "files",
          "Download a file from the central Hub file store by its id. destinationFolder is an absolute local folder (created if missing); omit it to save into Downloads\\WindowsAxon. Never overwrites: a name collision gets a numbered suffix. A call with the same id and folder resumes an interrupted download.",
          RiskLevel.Change,
          timeoutSeconds: 86400)]
    public async Task<object> DownloadAsync(string fileId,
                                            string? destinationFolder = null,
                                            CancellationToken cancellationToken = default)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(fileId);

        var result = await RequireClient().DownloadAsync(fileId,
                                                         destinationFolder,
                                                         Progress($"Downloading {fileId} from the Hub"),
                                                         cancellationToken);

        return new
        {
            result.File.Id,
            result.File.FileName,
            result.File.SizeBytes,
            result.File.Sha256,
            result.SavedPath,
        };
    }

    [Tool("hub_file_delete",
          "files",
          "Permanently delete a file from the central Hub file store by its id. The file disappears for every computer on the Hub. Fails while another computer downloads it. No undo.",
          RiskLevel.Danger)]
    public async Task<object> DeleteAsync(string fileId, CancellationToken cancellationToken = default)
    {
        var deleted = await RequireClient().DeleteAsync(fileId, cancellationToken);

        return new { Deleted = true, File = deleted };
    }

    private HubFileClient RequireClient() =>
        getClient()
        ?? throw new InvalidOperationException("The Hub file store needs Central Server mode. "
                                               + "Open Network settings first.");

    private Action<long, long> Progress(string message)
    {
        var lastBucket = 0;

        return (done, total) =>
        {
            if (total <= 0)
            {
                return;
            }

            var bucket = (int)(done * 4 / total);

            if (bucket > lastBucket && bucket < 4)
            {
                lastBucket = bucket;
                reportProgress($"{message} ({bucket * 25}%)");
            }
        };
    }
}
