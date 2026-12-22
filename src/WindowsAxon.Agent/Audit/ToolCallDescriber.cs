using System.Text.Json;
using System.Text.RegularExpressions;
using WindowsAxon.Agent.Guard;

namespace WindowsAxon.Agent.Audit;

/// <summary>Makes a short text from a tool call's arguments, so the chat shows what each call does.</summary>
public sealed partial class ToolCallDescriber
{
    public const int MaxLength = 120;

    // These keys usually say the most about the task, so they come first.
    private static readonly string[] LeadingKeys = ["command", "task", "prompt", "query", "sql", "url", "path", "name", "host", "group", "skillName"];

    private readonly Dictionary<string, string> _scriptTasks = [];

    /// <summary>Remembers what each created script does, so script_run can show it instead of the ID.</summary>
    public void Remember(AuditEntry entry)
    {
        if (entry is not { Kind: "call", Tool: "script_create", Success: true, Result: { } result })
        {
            return;
        }

        var created = Parse(result);
        var task = StringValue(created, "summary") ?? StringValue(Parse(entry.Arguments), "task");
        var id = StringValue(created, "id");
        if (task is not null && id is not null)
        {
            _scriptTasks[id] = task;
        }
    }

    public string Describe(string tool, string arguments)
    {
        var args = Parse(arguments);
        if (args is null)
        {
            return "";
        }

        if (tool == "script_run" && StringValue(args, "id") is { } id && _scriptTasks.TryGetValue(id, out var task))
        {
            var elevated = args.Value.TryGetProperty("elevated", out var e) && e.ValueKind == JsonValueKind.True;
            return Finish(elevated ? $"{task} (as administrator)" : task);
        }

        var parts = args.Value.EnumerateObject()
            .Select(p => (p.Name, Text: ScalarText(p.Value), IsString: p.Value.ValueKind == JsonValueKind.String))
            .Where(p => p.Text is not null && !OpaqueId().IsMatch(p.Text))
            .OrderBy(p => Array.IndexOf(LeadingKeys, p.Name) is var i and >= 0 ? i : LeadingKeys.Length)
            .ToList();

        // A lone string, such as a host or a query, reads well without its key; a lone number or flag does not.
        return parts switch
        {
            [] => "",
            [{ IsString: true } only] => Finish(only.Text!),
            _ => Finish(string.Join(", ", parts.Select(p => $"{p.Name}: {p.Text}"))),
        };
    }

    private static string Finish(string text)
    {
        var line = Whitespace().Replace(CardNumberMasker.Mask(text), " ").Trim();
        return line.Length <= MaxLength ? line : line[..(MaxLength - 1)] + "…";
    }

    private static JsonElement? Parse(string json)
    {
        try
        {
            using var document = JsonDocument.Parse(json);
            return document.RootElement.ValueKind == JsonValueKind.Object ? document.RootElement.Clone() : null;
        }
        catch (JsonException)
        {
            return null;
        }
    }

    private static string? StringValue(JsonElement? element, string name) =>
        element?.EnumerateObject()
            .FirstOrDefault(p => string.Equals(p.Name, name, StringComparison.OrdinalIgnoreCase)
                                 && p.Value.ValueKind == JsonValueKind.String
                                 && !string.IsNullOrWhiteSpace(p.Value.GetString()))
            .Value is { ValueKind: JsonValueKind.String } value
            ? value.GetString()
            : null;

    private static string? ScalarText(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.String when !string.IsNullOrWhiteSpace(value.GetString()) => value.GetString(),
        JsonValueKind.Number => value.GetRawText(),
        JsonValueKind.True => "true",
        JsonValueKind.False => "false",
        _ => null,
    };

    // Window IDs, script IDs, and snapshot refs mean nothing to the user.
    [GeneratedRegex("^(?=.*[0-9])(?=.*[a-fA-F])[0-9a-fA-F]{8,}$")]
    private static partial Regex OpaqueId();

    [GeneratedRegex(@"\s+")]
    private static partial Regex Whitespace();
}
