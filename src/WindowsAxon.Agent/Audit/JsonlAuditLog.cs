using System.Collections.Concurrent;
using System.Text.Json;
using WindowsAxon.Agent.Guard;

namespace WindowsAxon.Agent.Audit;

/// <summary>%LOCALAPPDATA%\WindowsAxon\logs\audit-YYYYMMDD.jsonl. One JSON object per line. No automatic delete.</summary>
/// <param name="written">Receives each masked entry after it is written, for example to forward it to the hub.</param>
public sealed class JsonlAuditLog(string folder, bool enabled = true, Action<AuditEntry>? written = null) : IAuditLog
{
    private const int MaxWriteAttempts = 4;
    private static readonly JsonSerializerOptions JsonOptions = new() { PropertyNamingPolicy = JsonNamingPolicy.CamelCase };
    // Each chat session creates its own log for the same file, so the lock is per file, not per instance.
    private static readonly ConcurrentDictionary<string, Lock> FileLocks = new(StringComparer.OrdinalIgnoreCase);

    public void Write(AuditEntry entry)
    {
        if (!enabled)
        {
            return;
        }

        var masked = entry with
        {
            Request = entry.Request is null ? null : CardNumberMasker.Mask(entry.Request),
            Arguments = CardNumberMasker.Mask(entry.Arguments),
            Result = entry.Result is null ? null : CardNumberMasker.Mask(entry.Result),
            Error = entry.Error is null ? null : CardNumberMasker.Mask(entry.Error),
        };
        var line = JsonSerializer.Serialize(masked, JsonOptions) + Environment.NewLine;
        var path = Path.GetFullPath(Path.Combine(folder, $"audit-{entry.Time.ToLocalTime():yyyyMMdd}.jsonl"));

        lock (FileLocks.GetOrAdd(path, _ => new Lock()))
        {
            Directory.CreateDirectory(folder);
            AppendWithRetry(path, line);
        }

        written?.Invoke(masked);
    }

    /// <summary>Another process, for example a second App instance, can hold the file for a short time.</summary>
    private static void AppendWithRetry(string path, string line)
    {
        for (var attempt = 1; ; attempt++)
        {
            try
            {
                File.AppendAllText(path, line);

                return;
            }
            catch (IOException) when (attempt < MaxWriteAttempts)
            {
                Thread.Sleep(20 * attempt);
            }
        }
    }
}
