using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Text.Json;

namespace WindowsAxon.WindowsTools.Documents;

internal sealed class DocumentCache : IDisposable
{
    private readonly string _folder;
    private readonly string _root;
    private readonly FileStream _lease;
    private readonly object _sync = new();

    public DocumentCache(string dataFolder)
    {
        var root = Path.Combine(dataFolder, "document-cache");
        _root = root;
        Directory.CreateDirectory(root);
        using var rootLock = AcquireRootLock(root);
        _folder = Path.Combine(root, Guid.NewGuid().ToString("N"));
        var user = WindowsIdentity.GetCurrent().User ?? throw new InvalidOperationException("Cannot identify the current user.");
        var security = new DirectorySecurity();
        security.SetOwner(user);
        security.SetAccessRuleProtection(true, false);
        security.AddAccessRule(new FileSystemAccessRule(user, FileSystemRights.FullControl,
            InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit, PropagationFlags.None, AccessControlType.Allow));
        new DirectoryInfo(_folder).Create(security);
        _lease = new FileStream(Path.Combine(_folder, ".lease"), FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None);
    }

    public DocumentIndex Get(string path, CancellationToken cancellationToken)
    {
        path = FileTools.SafeReadPath(path);
        if (Path.GetExtension(path).ToLowerInvariant() is not (".pdf" or ".docx" or ".pptx" or ".xlsx"))
            throw new ArgumentException("Only PDF and OpenXml (.docx, .pptx, .xlsx) files are supported.");
        var key = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(path.ToUpperInvariant())));
        var cachePath = Path.Combine(_folder, key + ".json");
        lock (_sync)
        {
            var file = new FileInfo(path);
            if (!file.Exists)
            {
                File.Delete(cachePath);
                throw new FileNotFoundException("Document not found.");
            }
            if (File.Exists(cachePath))
            {
                try
                {
                    var cached = JsonSerializer.Deserialize<DocumentIndex>(File.ReadAllText(cachePath));
                    if (cached is not null && cached.Length == file.Length && cached.LastWriteTimeUtc == file.LastWriteTimeUtc)
                    {
                        return cached;
                    }
                }
                catch (JsonException) { }
            }
            cancellationToken.ThrowIfCancellationRequested();
            var result = DocumentParser.Parse(path, cancellationToken);
            cancellationToken.ThrowIfCancellationRequested();
            file.Refresh();
            if (result.Length != file.Length || result.LastWriteTimeUtc != file.LastWriteTimeUtc)
            {
                throw new IOException("The document changed while it was being read. Try again.");
            }
            File.WriteAllText(cachePath, JsonSerializer.Serialize(result));
            return result;
        }
    }

    public static void ClearAbandoned(string dataFolder)
    {
        var root = Path.Combine(dataFolder, "document-cache");
        if (!Directory.Exists(root)) return;
        using var rootLock = AcquireRootLock(root);
        foreach (var folder in Directory.EnumerateDirectories(root))
        {
            if (!Guid.TryParseExact(Path.GetFileName(folder), "N", out _)) continue;
            try
            {
                using (new FileStream(Path.Combine(folder, ".lease"), FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None))
                {
                    foreach (var file in Directory.EnumerateFiles(folder, "*.json")) File.Delete(file);
                }
                Directory.Delete(folder, true);
            }
            catch (IOException) { }
            catch (UnauthorizedAccessException) { }
        }
    }

    private static FileStream AcquireRootLock(string root)
    {
        for (var attempt = 0; ; attempt++)
        {
            try { return new FileStream(Path.Combine(root, ".lock"), FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None); }
            catch (IOException) when (attempt < 100) { Thread.Sleep(20); }
        }
    }

    public void Dispose()
    {
        lock (_sync)
        {
            using var rootLock = AcquireRootLock(_root);
            _lease.Dispose();
            if (Directory.Exists(_folder)) Directory.Delete(_folder, true);
        }
    }
}
