using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Xml.Linq;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tests.Fakes;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Agent.Undo;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.Agent.Tests.Tools;

public sealed class ScheduledTaskToolsTests : IDisposable
{
    private const string Sid = "S-1-5-21-100-200-300-1001";
    private readonly string _folder = Path.Combine(Path.GetTempPath(), "windowsaxon-scheduled-" + Guid.NewGuid().ToString("N"));

    [Theory]
    [InlineData(@"\WINDOWSAXON\Daily Notes")]
    [InlineData(@"\WindowsAxon - Daily Notes")]
    public void Managed_paths_include_the_root_fallback(string path) =>
        Assert.Equal(path, ScheduledTaskTools.ValidatePath(path));

    [Theory]
    [InlineData(@"WindowsAxon\Task")]
    [InlineData(@"\WindowsAxon\..\Task")]
    [InlineData(@"\WindowsAxon\\Task")]
    [InlineData(@"\WindowsAxon\   ")]
    [InlineData(@"\other\WindowsAxon - Task")]
    [InlineData(@"\WindowsAxonOther\Task")]
    public void Write_paths_reject_traversal_and_unmanaged_tasks(string path) =>
        Assert.Throws<ArgumentException>(() => ScheduledTaskTools.ValidatePath(path));

    [Fact]
    public void Other_tasks_require_explicit_read_scope()
    {
        const string path = @"\Microsoft\Windows\Other Task";
        Assert.Throws<ArgumentException>(() => ScheduledTaskTools.ValidatePath(path));
        Assert.Equal(path, ScheduledTaskTools.ValidatePath(path, managedOnly: false));
    }

    [Theory]
    [InlineData("once", "TimeTrigger", "", "")]
    [InlineData("daily", "CalendarTrigger", "DaysInterval", "3")]
    [InlineData("weekly", "CalendarTrigger", "WeeksInterval", "1")]
    [InlineData("logon", "LogonTrigger", "UserId", Sid)]
    public void Triggers_use_local_time_and_the_current_account(string schedule, string element, string field, string value)
    {
        var trigger = ScheduledTaskTools.BuildTrigger(schedule, schedule == "logon" ? "" : "2030-12-20T09:00",
                                                     ["friday", "Monday"], 3, Sid);
        Assert.Equal(element, trigger.Name.LocalName);
        var ns = trigger.Name.Namespace;
        Assert.Equal(schedule == "logon" ? null : "2030-12-20T09:00:00", (string?)trigger.Element(ns + "StartBoundary"));

        if (field.Length > 0)
        {
            Assert.Equal(value, trigger.Descendants(ns + field).Single().Value);
        }

        if (schedule == "weekly")
        {
            Assert.Equal(["Monday", "Friday"],
                         trigger.Descendants(ns + "DaysOfWeek").Single().Elements().Select(day => day.Name.LocalName));
        }
    }

    [Theory]
    [InlineData("daily")]
    [InlineData("weekly")]
    public void Recurring_triggers_accept_a_local_time_without_a_date(string schedule)
    {
        var trigger = ScheduledTaskTools.BuildTrigger(schedule, "09:00", ["Monday"], 1, Sid);
        Assert.EndsWith("T09:00:00", trigger.Element(trigger.Name.Namespace + "StartBoundary")!.Value);
    }

    [Theory]
    [InlineData("daily", "2030-12-20T09:00Z", 1, "Monday")]
    [InlineData("daily", "2030-12-20T09:00", 0, "Monday")]
    [InlineData("weekly", "2030-12-20T09:00", 1, "1")]
    [InlineData("startup", "", 1, "Monday")]
    public void Invalid_triggers_are_rejected(string schedule, string start, int everyDays, string day) =>
        Assert.ThrowsAny<ArgumentException>(() => ScheduledTaskTools.BuildTrigger(schedule, start, [day], everyDays, Sid));

    [Fact]
    public async Task Script_approval_shows_complete_code_and_rejects_a_changed_draft()
    {
        var code = "# " + new string('x', 2500) + "\nWrite-Output 'scheduled-script'";
        using var model = new ScriptedChatClient().Reply(JsonSerializer.Serialize(new { Code = code, Summary = "test", Packages = Array.Empty<string>() }));
        var scripts = new ScriptTools(model, _folder, "test");
        var draft = JsonSerializer.SerializeToElement(await scripts.Create("powershell", "test",
                                                                          TestContext.Current.CancellationToken));
        var tools = new ScheduledTaskTools(new UndoJournal(_folder, TimeProvider.System), scripts, _folder, "test");
        var id = draft.GetProperty("Id").GetString()!;
        var call = new FunctionCallContent("test", "task_create", new Dictionary<string, object?>
        {
            ["name"] = "Daily Notes", ["scriptId"] = id, ["schedule"] = "daily", ["start"] = "2030-12-20T09:00"
        });
        var catalog = new ToolCatalog();
        ToolRegistration.Add(catalog, tools);
        var ordinary = new ApprovalPolicy(catalog, [tools], ApprovalLevel.Local).Decide(call);
        Assert.Equal(ApprovalOutcome.Ask, ordinary.Outcome);
        Assert.Contains(code, ordinary.Note);
        Assert.Equal(ApprovalOutcome.AutoApprove, new ApprovalPolicy(catalog, [tools], ApprovalLevel.All).Decide(call).Outcome);
        await File.WriteAllTextAsync(draft.GetProperty("Path").GetString()!, "changed", TestContext.Current.CancellationToken);
        var changed = new ApprovalPolicy(catalog, [tools], ApprovalLevel.Local).Decide(call);
        Assert.Equal(ApprovalOutcome.Ask, changed.Outcome);
        Assert.Contains("could not be verified", changed.Note);
        Assert.Throws<InvalidOperationException>(() => scripts.ReadScheduledScript(id));
    }

    [Fact]
    public void An_unknown_script_id_returns_an_approval_card_instead_of_throwing()
    {
        using var model = new ScriptedChatClient();
        var scripts = new ScriptTools(model, _folder, "test");
        var tools = new ScheduledTaskTools(new UndoJournal(_folder, TimeProvider.System), scripts, _folder, "test");
        const string unknown = "from-another-session";
        var call = new FunctionCallContent("test", "task_create", new Dictionary<string, object?>
        {
            ["name"] = "Daily Notes", ["scriptId"] = unknown, ["schedule"] = "daily"
        });
        var catalog = new ToolCatalog();
        ToolRegistration.Add(catalog, tools);

        var decision = new ApprovalPolicy(catalog, [tools], ApprovalLevel.Local).Decide(call);

        Assert.Equal(ApprovalOutcome.Ask, decision.Outcome);
        Assert.Contains("could not be verified", decision.Note);
        Assert.Throws<ArgumentException>(() => scripts.ReadScheduledScript(unknown));
    }

    [Fact]
    public void Monitoring_without_managed_tasks_returns_no_warning()
    {
        var history = new ScheduledTaskHistory(_folder) { ManagedTasksExist = () => false };

        var result = history.Check(TestContext.Current.CancellationToken);

        Assert.Empty(result.Failures);
        Assert.Null(result.Warning);
        Assert.Null(result.Bookmark);
    }

    [Fact]
    public void Script_copy_uses_stable_storage_and_does_not_overwrite_modified_bytes()
    {
        var bytes = Encoding.UTF8.GetBytes("Write-Output '台灣'");
        var hash = Convert.ToHexString(SHA256.HashData(bytes));
        var path = ScheduledTaskTools.SaveScript(_folder, "Daily Notes", ".ps1", hash, bytes);
        Assert.Equal(Path.Combine(_folder, $"Daily Notes-{hash[..8]}.ps1"), path);
        Assert.Equal(bytes, File.ReadAllBytes(path));
        Assert.Equal(path, ScheduledTaskTools.SaveScript(_folder, "Daily Notes", ".ps1", hash, bytes));
        File.WriteAllText(path, "changed");
        Assert.Throws<InvalidOperationException>(() => ScheduledTaskTools.SaveScript(_folder, "Daily Notes", ".ps1", hash, bytes));
    }

    [Fact]
    public void A_success_after_a_failure_does_not_hide_the_failure()
    {
        var time = new DateTime(2030, 12, 20, 9, 0, 0);
        var path = @"\WindowsAxon - Daily Notes";
        var failed = ScheduledTaskHistory.ReadFailure(Event(201, path, 15), time);
        Assert.NotNull(failed);
        Assert.Equal(15u, failed.Code);
        Assert.Equal(time, failed.Time);
        Assert.Null(ScheduledTaskHistory.ReadFailure(Event(201, path, 0), time.AddMinutes(5)));
        Assert.Null(ScheduledTaskHistory.ReadFailure(Event(201, @"\Other\Daily Notes", 15), time));
    }

    [Fact]
    public void History_reports_launch_failures_and_power_shell_policy_blocks()
    {
        var time = new DateTime(2030, 12, 20, 9, 0, 0);
        var path = @"\WindowsAxon\Notepad";
        var refused = ScheduledTaskHistory.ReadFailure(Event(203, path, 0x80070002), time);
        Assert.Contains("could not launch", Assert.IsType<ScheduledTaskHistory.Failure>(refused).Message);
        var policy = ScheduledTaskHistory.ReadFailure(Event(201, path, ScheduledTaskTools.PowerShellPolicyBlocked,
                                                            @"C:\Windows\System32\powershell.exe"), time);
        Assert.Contains("PowerShell policy blocked", Assert.IsType<ScheduledTaskHistory.Failure>(policy).Message);
        var wrappedPolicy = Assert.IsType<ScheduledTaskHistory.Failure>(
            ScheduledTaskHistory.ReadFailure(Event(201, path, 0x80077A01, @"C:\Windows\System32\powershell.exe"), time));
        Assert.Contains("PowerShell policy blocked", wrappedPolicy.Message);
    }

    [Theory]
    [InlineData(100, null, "Started")]
    [InlineData(102, null, "RunEnded")]
    [InlineData(111, null, "Stopped")]
    [InlineData(201, 0u, "ActionSucceeded")]
    [InlineData(201, 0x80070007u, "Failed")]
    public void Execution_history_keeps_task_events_and_action_results_distinct(int id, uint? code, string status)
    {
        var time = new DateTime(2030, 12, 20, 9, 0, 0);
        var path = @"\WindowsAxon\Daily Notes";
        var xml = Event(id, path, code);
        var history = ScheduledTaskHistory.ReadHistoryEvent(xml, time, path.ToUpperInvariant());
        Assert.NotNull(history);
        Assert.Equal(id, history.EventId);
        Assert.Equal(time, history.Time);
        Assert.Equal("{27681C23-B104-4FB8-94FD-65F60620D94C}", history.InstanceId);
        Assert.Equal(status, history.Status);
        Assert.Equal(code, history.Code);
        Assert.Null(ScheduledTaskHistory.ReadHistoryEvent(xml, time, @"\WindowsAxon\Archive\Daily Notes"));
    }

    [Fact]
    public void History_rejects_invalid_limits_or_implicit_reads_of_other_tasks()
    {
        using var model = new ScriptedChatClient();
        var tools = new ScheduledTaskTools(new UndoJournal(_folder, TimeProvider.System),
                                           new ScriptTools(model, _folder, "test"), _folder, "test");
        var cancellationToken = TestContext.Current.CancellationToken;
        Assert.Throws<ArgumentException>(() => tools.History(@"\Other\Daily Notes", cancellationToken: cancellationToken));
        Assert.Throws<ArgumentOutOfRangeException>(() => tools.History(@"\WindowsAxon\Daily Notes", maxEvents: 51,
                                                                      cancellationToken: cancellationToken));
    }

    private static string Event(int id, string path, uint? code, string action = "notepad.exe")
    {
        XNamespace ns = "http://schemas.microsoft.com/win/2004/08/events/event";

        return new XElement(ns + "Event", new XElement(ns + "System", new XElement(ns + "EventID", id)),
            new XElement(ns + "EventData",
                new XElement(ns + "Data", new XAttribute("Name", "TaskName"), path),
                new XElement(ns + "Data", new XAttribute("Name", id is 100 or 102 or 111 ? "InstanceId" : "TaskInstanceId"),
                             "{27681C23-B104-4FB8-94FD-65F60620D94C}"),
                new XElement(ns + "Data", new XAttribute("Name", "ActionName"), action),
                code is { } value ? new XElement(ns + "Data", new XAttribute("Name", "ResultCode"), value) : null)).ToString();
    }

    public void Dispose()
    {
        if (Directory.Exists(_folder))
        {
            Directory.Delete(_folder, recursive: true);
        }
    }
}
