namespace WindowsAxon.Agent.SubAgents;

/// <summary>The sub-agents of ToolSelection = SubAgents. The main agent keeps the groups in MainGroups and the AlwaysInclude tools.</summary>
public static class SubAgentCatalog
{
    public static readonly IReadOnlySet<string> MainGroups = new HashSet<string>
    {
        "utilities"
    };

    private static readonly string[] PaintTools =
    [
        "paint_new_canvas",
        "paint_draw_shape",
        "paint_draw_free",
        "paint_add_text",
        "paint_save"
    ];

    private const string SnapshotRule = "To act inside a window or web page, take a snapshot first, then use the ref numbers.";
    private const string NoSendRule = "Do not click send, buy, delete, or similar buttons unless the task asks for it.";

    public static readonly IReadOnlyList<SubAgentDefinition> All =
    [
        new("diagnostics",
            "system information, performance, disks, processes, services; network configuration, ping, DNS, ports; Windows event logs",
            ["system", "network", "eventlog"],
            []),
        new("files",
            "list, find, read, copy, move, delete files and folders; folder permissions",
            ["files"],
            []),
        new("config",
            "wallpaper and theme; volume, brightness, power plan; read and change HKCU registry values",
            ["personalize", "devices", "registry"],
            []),
        new("printers",
            "printers, default printer, print queue, test page",
            ["printers"],
            []),
        new("apps",
            "list apps, find and install apps with winget; scan, download, and install Windows updates and read update history; open Settings pages, Control Panel items, and management consoles such as Disk Management or Device Manager for the user to see",
            ["apps", "settings"],
            [
                "For Windows management consoles, use admin_tool_open. Disk Management is diskmgmt.msc; Device Manager is devmgmt.msc.",
                "Settings pages and consoles are opened for the user to see; you cannot read values from them.",
            ]),
        new("browser",
            "show and control a web page in Chrome or Edge when the user asks to open a site or work in a page",
            ["browser"],
            [
                "To open a web site, even in a named browser such as Chrome or Edge, use browser_open.",
                "These tools show a browser window. Use them only when the task is to open a site or work in a web page. If the task is only to look up information, answer Cannot do this: use the web agent.",
                SnapshotRule,
                NoSendRule,
            ]),
        new("web",
            "look up a public web page without showing a browser",
            ["web"],
            [
                "Use web_search, then web_read on one result URL when the search snippet is not enough.",
                "These tools stay hidden. Do not ask to open a browser window.",
                "If a page is blocked or requires sign-in or a CAPTCHA, say so in the final answer and do not claim the page was read.",
            ]),
        new("desktop",
            "control an app window that is already open: read its controls and text, click, type, press keys, take a screenshot. Last resort",
            ["desktop_ui"],
            [
                "Find the window with ui_list_windows first.",
                SnapshotRule,
                NoSendRule,
            ],
            ExtraTools: ["ui_list_windows"],
            ExcludedTools: PaintTools),
        new("paint",
            "draw shapes, freehand paths, and text in a Paint window that is already open, and save the image",
            [],
            [
                "Find the Paint window with ui_list_windows first. If Paint is not open, say so.",
                "Use ui_screenshot to check the drawing when needed.",
            ],
            ExtraTools: [.. PaintTools, "ui_list_windows", "ui_focus_window", "ui_screenshot"]),
        new("scheduler",
            "list, inspect, create, delete, enable, disable, or run Windows scheduled tasks; view execution history",
            ["schedule_tasks"],
            [
                "Use scheduled task tools for all scheduling operations.",
                "Include tasks from other programs only when the user asks for them.",
            ]),
        new("scripts",
            "run a single Windows command or command-line utility (command_run), or write and run a PowerShell or Python script when no other agent can do the task",
            ["scripts"],
            [
                "Use command_run for a single Windows command or command-line utility; use script_create and script_run for multi-step logic.",
                "Create the script with script_create. Use script_run when the task needs immediate execution.",
                "For a script the user wants to schedule, create it without running it and return its script ID for the scheduler.",
                "Use the scheduler agent for scheduled task operations.",
                "A script exit code of 0 confirms only script completion, not that an application opened.",
                "A script that restarts a service must print the process ID or start time before and after, and report the restart as failed if they did not change.",
                "Call script_run with elevated true only when the change needs administrator rights or the user explicitly asks to run the script as administrator; Windows then asks the user to approve it.",
            ]),
    ];

    public static SubAgentDefinition? Find(string name) => All.FirstOrDefault(a => a.Name == name);
}
