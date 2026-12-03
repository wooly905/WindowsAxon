using WindowsAxon.Agent.Tools;

namespace WindowsAxon.Agent.Selection;

/// <summary>Active skills and groups, and the step counter, for the current request of one session.</summary>
public sealed class ToolSelectionState(ToolCatalog catalog, int maxActiveTools, StepBudget? budget = null)
{
    public const int BaseLimit = StepBudget.BaseLimit;
    public const int AppControlLimit = StepBudget.AppControlLimit;
    public const int ExtensionSteps = StepBudget.ExtensionSteps;

    private readonly Dictionary<string, (IReadOnlyList<string> Tools, long LastUsed)> _active = [];
    private long _clock;
    private readonly List<string> _history = [];

    /// <summary>Every key activated in the current request, in order (for the evaluation).</summary>
    public IReadOnlyList<string> ActivationHistory => _history;

    public IReadOnlyList<string> ActiveKeys => _active.Keys.ToList();

    public IReadOnlySet<string> ActiveToolNames => _active.Values.SelectMany(v => v.Tools).ToHashSet();

    /// <summary>Steps of the current request. A sub-agent shares the budget of the main agent.</summary>
    public StepBudget Budget { get; } = budget ?? new StepBudget();

    public int StepCount => Budget.StepCount;

    public int StepLimit => Budget.StepLimit;

    public bool ExtensionUsed => Budget.ExtensionUsed;

    /// <summary>The user did not extend the limit: the model may only give a final answer.</summary>
    public bool MustFinish
    {
        get => Budget.MustFinish;
        set => Budget.MustFinish = value;
    }

    /// <summary>The last run ended with ask_user; the next user message is a reply.</summary>
    public bool AwaitingReply
    {
        get; set;
    }

    /// <summary>ToolSelection = All: the model sees every tool, so every tool is active.</summary>
    public bool AllToolsActive
    {
        get; init;
    }

    public bool IsActive(string toolName) => AllToolsActive || catalog.IsBaseTool(toolName)
        || ActiveToolNames.Contains(toolName);

    public ActivationResult Activate(string key, IReadOnlyList<string> tools)
    {
        _history.Add(key);
        _active[key] = (tools, ++_clock);
        bool appControlGroup = key.StartsWith("group:", StringComparison.Ordinal) && ToolCatalog.AppControlGroups.Contains(ActivationResult.ShortName(key));

        if (appControlGroup || tools.Any(IsAppControlTool))
        {
            Budget.AppControlUsed = true; // a group or a skill with browser or desktop_ui tools
        }

        List<(string, IReadOnlyList<string>)> removed = new List<(string, IReadOnlyList<string>)>();

        while (CountedTools() > maxActiveTools && _active.Count > 1)
        {
            KeyValuePair<string, (IReadOnlyList<string> Tools, long LastUsed)> oldest = _active.Where(a => a.Key != key).MinBy(a => a.Value.LastUsed);
            _active.Remove(oldest.Key);
            removed.Add((oldest.Key, oldest.Value.Tools.Where(t => !catalog.IsBaseTool(t)).ToList()));
        }

        return new ActivationResult(key, removed);
    }

    /// <summary>ToolSelection = SubAgents: records a delegate call in the activation history.</summary>
    public void RecordDelegation(string agent) => _history.Add($"agent:{agent}");

    public void MarkUsed(string toolName)
    {
        if (IsAppControlTool(toolName))
        {
            Budget.AppControlUsed = true; // covers ToolSelection = All, where no group is activated
        }

        foreach (var key in _active.Where(a => a.Value.Tools.Contains(toolName)).Select(a => a.Key).ToList())
        {
            _active[key] = (_active[key].Tools, ++_clock);
        }
    }

    public void CountStep() => Budget.CountStep();

    public void Extend() => Budget.Extend();

    /// <summary>The active groups and skills with their tools, least recently used first.</summary>
    public IReadOnlyList<KeyValuePair<string, IReadOnlyList<string>>> SaveActive() =>
        [.. _active.OrderBy(a => a.Value.LastUsed).Select(a => KeyValuePair.Create(a.Key, a.Value.Tools))];

    /// <summary>Continues a request saved before the app restarted: the same active tools and activation history.</summary>
    public void RestoreActive(IEnumerable<KeyValuePair<string, IReadOnlyList<string>>> active, IEnumerable<string> history)
    {
        _active.Clear();
        foreach (var (key, tools) in active)
        {
            _active[key] = (tools, ++_clock);
        }

        _history.Clear();
        _history.AddRange(history);
    }

    public void StartRequest()
    {
        _active.Clear();
        _history.Clear();
        Budget.Reset();
        AwaitingReply = false;
    }

    private bool IsAppControlTool(string toolName) => catalog.Find(toolName) is { AlwaysInclude: false } entry && ToolCatalog.AppControlGroups.Contains(entry.Group);

    private int CountedTools() => ActiveToolNames.Count(t => !catalog.IsBaseTool(t));
}
