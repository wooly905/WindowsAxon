using System.Text.Json;
using System.Text.Json.Serialization;

namespace WindowsAxon.App.Updates;

public sealed record ChatSnapshotMessage(string Speaker, string Text, MessageKind Kind, DateTimeOffset? Time);

public sealed record ChatSnapshotConversation(string? Peer,
                                              string ConversationId,
                                              int Unread,
                                              DateTimeOffset? LastMessageTime,
                                              IReadOnlyList<ChatSnapshotMessage> Messages);

/// <summary>
/// The open chat: every conversation, the selected one, the unsent input, the local agent session,
/// and the remote sessions that other computers keep with this computer.
/// </summary>
public sealed record ChatSnapshot(string? ActivePeer,
                                  string Input,
                                  bool LocalAwaitingReply,
                                  IReadOnlyList<ChatSnapshotConversation> Conversations,
                                  JsonElement? LocalAgent,
                                  IReadOnlyDictionary<string, JsonElement>? RemoteAgents = null);

/// <summary>Keeps the open chat across the restart after an update. The new process reads the file once and deletes it.</summary>
public sealed class ChatSnapshotFile(string path)
{
    /// <summary>The command-line argument that tells the new process to restore the chat.</summary>
    public const string RestoreArgument = "--restore-chat";

    private static readonly JsonSerializerOptions JsonOptions = new()
    {
        Converters = { new JsonStringEnumConverter() },
    };

    public static string DefaultPath => Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                                                     "WindowsAxon",
                                                     "restore-chat.json");

    public void Save(ChatSnapshot snapshot)
    {
        var temporaryPath = $"{path}.{Guid.NewGuid():N}.tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(path))!);
            File.WriteAllText(temporaryPath, JsonSerializer.Serialize(snapshot, JsonOptions));
            File.Move(temporaryPath, path, overwrite: true);
        }
        finally
        {
            File.Delete(temporaryPath);
        }
    }

    /// <summary>Reads and deletes the saved chat. Returns null when there is no readable chat.</summary>
    public ChatSnapshot? Take()
    {
        try
        {
            return File.Exists(path) ? JsonSerializer.Deserialize<ChatSnapshot>(File.ReadAllText(path), JsonOptions) : null;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            return null;
        }
        finally
        {
            Delete();
        }
    }

    /// <summary>Deletes a saved chat that no restarted process read, for example after the new version failed to start.</summary>
    public void DeleteIfOlderThan(TimeSpan age)
    {
        try
        {
            if (File.Exists(path) && DateTime.UtcNow - File.GetLastWriteTimeUtc(path) > age)
            {
                File.Delete(path);
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
        }
    }

    public void Delete()
    {
        try
        {
            File.Delete(path);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
        }
    }
}
