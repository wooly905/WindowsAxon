using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Selection;
using WindowsAxon.Agent.Settings;

namespace WindowsAxon.Agent.Tools;

/// <summary>enable_tools: the model enables one tool group for this request.</summary>
public sealed class EnableToolsFunction : AIFunction
{
    private static readonly Dictionary<string, string> GroupDescriptions = new()
    {
        ["system"] = "system information, performance, disks, processes, services",
        ["schedule_tasks"] = "list, inspect, create, delete, enable, disable, or run Windows scheduled tasks; view execution history",
        ["files"] = "list, find, read, copy, move, delete files; folder owner and permissions (acl_get)",
        ["registry"] = "read and change HKCU registry values",
        ["printers"] = "printers, default printer, print queue",
        ["eventlog"] = "Windows event logs",
        ["personalize"] = "wallpaper and theme",
        ["devices"] = "volume, brightness, power plan",
        ["settings"] = "open Settings pages, Control Panel items, Disk Management (diskmgmt.msc), Device Manager, and management consoles via admin_tool_open for the user to see; cannot read values from them",
        ["network"] = "network configuration, ping, DNS, ports",
        ["apps"] = "list apps, refresh the app index, find and install apps with winget; scan, download, and install Windows updates and read update history",
        ["browser"] = "show and control a web page in Chrome or Edge when the user asks to open a site or work in a page",
        ["web"] = "search and read public web pages in a hidden browser; no window is shown",
        ["desktop_ui"] = "control an open app or Settings window (ui_snapshot, ui_click, ui_type, ui_press_keys); draw in Paint. Use when the user asks to work in a window or when a PowerShell script fails or cannot do the task",
        ["scripts"] = "run a single Windows command or command-line utility (command_run), or write and run a PowerShell or Python script (script_create, script_run) for multi-step logic when no dedicated tool can do the task; script_run elevated true only for an administrator change or when the user explicitly asks to run as administrator, which Windows asks the user to approve",
        ["utilities"] = "calculator, clipboard, undo changes, read built-in terminal output (terminal_read)",
    };

    private readonly ToolCatalog _catalog;
    private readonly ToolSelectionState _state;
    private readonly JsonElement _schema;

    /// <param name="extraDescriptions">Descriptions of groups added at run time, for example MCP servers.</param>
    public EnableToolsFunction(ToolCatalog catalog,
                               ToolSelectionState state,
                               IReadOnlyDictionary<string, string>? extraDescriptions = null)
    {
        _catalog = catalog;
        _state = state;
        var groups = new JsonArray();
        foreach (var group in catalog.Groups)
        {
            groups.Add(group);
        }

        _schema = JsonSerializer.SerializeToElement(new JsonObject
        {
            ["type"] = "object",
            ["properties"] = new JsonObject { ["group"] = new JsonObject { ["type"] = "string", ["enum"] = groups } },
            ["required"] = new JsonArray("group"),
        });

        string Lines(IEnumerable<string> names) =>
            string.Join("\n", names.Select(g => $"{g}: {GroupDescriptions.GetValueOrDefault(g) ?? extraDescriptions?.GetValueOrDefault(g) ?? g}"));
        var mcp = catalog.Groups.Where(g => g.StartsWith(McpServerSettings.GroupPrefix, StringComparison.Ordinal)).ToList();
        Description = mcp.Count == 0
            ? "Enable one tool group for this request. Groups:\n" + Lines(catalog.Groups)
            : "Enable one tool group for this request.\nMCP servers. Use one first when the request matches its topic:\n" + Lines(mcp) +
              "\nBuilt-in groups:\n" + Lines(catalog.Groups.Except(mcp));
    }

    public override string Name => "enable_tools";

    public override string Description
    {
        get;
    }

    public override JsonElement JsonSchema => _schema;

    protected override ValueTask<object?> InvokeCoreAsync(AIFunctionArguments arguments,
                                                          CancellationToken cancellationToken)
    {
        var group = arguments.TryGetValue("group", out var value) ? value?.ToString() : null;
        if (group is null || !_catalog.Groups.Contains(group))
        {
            return ValueTask.FromResult<object?>($"Unknown group '{group}'. Groups: {string.Join(", ", _catalog.Groups)}.");
        }

        return ValueTask.FromResult<object?>(_state.Activate($"group:{group}", _catalog.ToolsInGroup(group))
            .Describe());
    }
}
