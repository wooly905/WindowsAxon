using System.Text.Json;
using WindowsAxon.Mesh.Updates;

namespace WindowsAxon.App.Updates;

/// <summary>Stores the release version the user chose to skip and the automatic update choice.</summary>
public sealed class UpdateState(string path)
{
    public static string DefaultPath => Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                                                     "WindowsAxon",
                                                     "update.json");

    public string? LoadSkippedVersion() =>
        TryLoad("SkippedVersion", out var skipped) && skipped.ValueKind == JsonValueKind.String
            ? skipped.GetString()
            : null;

    /// <summary>True unless the user turned automatic updates off.</summary>
    public bool LoadAutoUpdate() =>
        !TryLoad("AutoUpdate", out var autoUpdate) || autoUpdate.ValueKind != JsonValueKind.False;

    public void SaveSkippedVersion(Version version) =>
        Save(UpdateChecker.Normalize(version).ToString(), LoadAutoUpdate());

    public void SaveAutoUpdate(bool enabled) => Save(LoadSkippedVersion(), enabled);

    private bool TryLoad(string name, out JsonElement value)
    {
        value = default;
        try
        {
            if (!File.Exists(path))
            {
                return false;
            }

            using var document = JsonDocument.Parse(File.ReadAllText(path));

            if (document.RootElement.ValueKind != JsonValueKind.Object
                || !document.RootElement.TryGetProperty(name, out var property))
            {
                return false;
            }

            value = property.Clone();

            return true;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            return false;
        }
    }

    private void Save(string? skippedVersion, bool autoUpdate)
    {
        var json = JsonSerializer.Serialize(new { SkippedVersion = skippedVersion, AutoUpdate = autoUpdate },
                                            new JsonSerializerOptions { WriteIndented = true });
        var temporaryPath = $"{path}.{Guid.NewGuid():N}.tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(path))!);
            File.WriteAllText(temporaryPath, json);
            File.Move(temporaryPath, path, overwrite: true);
        }
        finally
        {
            File.Delete(temporaryPath);
        }
    }
}
