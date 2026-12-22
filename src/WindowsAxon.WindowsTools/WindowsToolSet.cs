using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Agent.Undo;
using WindowsAxon.WindowsTools.Documents;

namespace WindowsAxon.WindowsTools;

public sealed class WindowsToolSet : IDisposable
{
    private readonly BrowserTools _browser;
    private readonly WebTools _web;
    private readonly DocumentTools _documents;
    private readonly IReadOnlyList<IApprovalRule> _rules;
    private readonly List<McpServerTools> _mcpServers = [];

    /// <summary>The personal skills folder in a data folder. New chats load skills from it.</summary>
    public static string SkillsFolder(string dataFolder) => Path.Combine(dataFolder, "skills");

    public static void ClearAbandonedDocumentCaches(string dataFolder) => DocumentCache.ClearAbandoned(dataFolder);

    public IReadOnlyList<IApprovalRule> ApprovalRules => [.. _rules, .. _mcpServers];

    public WindowsToolSet(ToolCatalog catalog,
                          IChatClient model,
                          string dataFolder,
                          string session,
                          Func<string, nint> resolveWindow,
                          Action emergencyStop,
                          Action<bool> inputActive,
                          IEnumerable<string>? allowedPrivateHosts = null,
                          Func<int>? contextWindow = null,
                          TerminalBuffer? terminalBuffer = null)
    {
        var journal = new UndoJournal(Path.Combine(dataFolder, "undo"), TimeProvider.System);
        var skills = SkillsFolder(dataFolder);
        var files = new FileTools(journal, session, skills);
        _documents = new DocumentTools(dataFolder, contextWindow ?? (() => 16384));
        var registry = new RegistryTools(journal, session);
        var settings = new SettingsTools(journal, session);
        var software = new SoftwareTools();
        var windowsUpdate = new WindowsUpdateTools(dataFolder, session);
        var utilities = new UtilityTools();
        var ui = new DesktopUiTools(resolveWindow, emergencyStop, inputActive);
        var paint = new PaintTools(ui, skills);
        var scripts = new ScriptTools(model, dataFolder, session);
        var commands = new CommandTools(terminalBuffer);
        var scheduledTasks = new ScheduledTaskTools(journal, scripts, dataFolder, session);
        _browser = new BrowserTools(dataFolder);
        _web = new WebTools(dataFolder, allowedPrivateHosts);
        foreach (var provider in new object[] {
            new SystemTools(),
            files,
            _documents,
            registry,
            settings,
            software,
            windowsUpdate,
            utilities,
            _browser,
            _web,
            ui,
            new ScreenshotTools(ui),
            paint,
            scripts,
            commands,
            scheduledTasks
        })
        {
            ToolRegistration.Add(catalog, provider);
        }

        ToolRegistration.Add(catalog, new UndoTools(journal, [files, registry, settings, scheduledTasks], session));
        _rules = [_browser, ui, paint, scripts, commands, scheduledTasks, software, windowsUpdate, utilities, new UndoApprovalRule(journal)];
    }

    /// <summary>Registers the tools of a connected MCP server. Dispose closes its connection.</summary>
    public void AddMcpServer(ToolCatalog catalog, McpServerTools server)
    {
        _mcpServers.Add(server);
        server.Register(catalog);
    }

    public void Dispose()
    {
        _documents.Dispose();
        _web.Dispose();
        Task.Run(async () =>
        {
            await _browser.DisposeAsync();
            foreach (var server in _mcpServers)
            {
                await server.DisposeAsync();
            }
        }).GetAwaiter().GetResult();
    }

    /// <summary>Closes the hidden research browser and leaves the visible browser windows open.</summary>
    public void CloseResearchBrowser() => _web.Close();

    public void StopBrowser()
    {
        _browser.CancelPending();
        _web.Close();
    }

    private sealed class UndoApprovalRule(UndoJournal journal) : IApprovalRule
    {
        public bool AppliesTo(string toolName) => toolName == "undo_last";

        public ApprovalDecision Decide(FunctionCallContent call)
        {
            var id = call.Arguments is { } arguments
                && arguments.TryGetValue("id", out var value) ? value?.ToString() : null;
            var entry = id is null ? journal.List().FirstOrDefault(journal.IsNewest) : journal.Find(id);
            return new(ApprovalOutcome.Ask,
                       false,
                       entry is null ? "Restore a recorded setting change?" : $"Restore {entry.Target} from {entry.NewValue} to {entry.PreviousValue}? Later changes may be overwritten when force=true.");
        }
    }
}
