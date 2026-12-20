using System.Diagnostics;
using System.Diagnostics.Eventing.Reader;
using System.Globalization;
using System.IO;
using System.Text.Json;
using System.Xml.Linq;
using ToolCall = WindowsAxon.Integration.Tests.DesktopApp.ToolCall;

namespace WindowsAxon.Integration.Tests;

public sealed class ScheduledTaskTests
{
    [Fact]
    public async Task App_creates_lists_inspects_disables_enables_runs_and_deletes_a_task()
    {
        using var scheduler = new SchedulerFixture();
        var name = scheduler.Name("lifecycle");
        var path = "";
        var runRequested = DateTime.MaxValue;
        var token = TestContext.Current.CancellationToken;

        await DesktopApp.RunAsync($"Test the scheduled task lifecycle for {name}.", [
            new("task_create", CreateArgs(name, "once", 0), observation =>
            {
                path = RegisteredPath(scheduler, name, observation);
                Assert.True(scheduler.Enabled(path));
                Assert.Contains("TimeTrigger", scheduler.Xml(path));
            }),
            new("task_list", new { name }, observation =>
            {
                var item = Assert.Single(Parse(observation).EnumerateArray());
                Assert.Equal(path, Field(item, "Path").GetString());
            }),
            new("task_get", () => new { path }, observation =>
            {
                var detail = Parse(observation);
                Assert.Contains("TimeTrigger", Field(detail, "Triggers").GetString());
                Assert.Contains("InteractiveToken", Field(detail, "Principal").GetString());
                Assert.Contains("cmd.exe", Field(detail, "Actions").GetString(), StringComparison.OrdinalIgnoreCase);
            }),
            new("task_set_enabled", () => new { path, enabled = false }, observation =>
            {
                Assert.False(Field(Parse(observation), "Enabled").GetBoolean());
                Assert.False(scheduler.Enabled(path));
            }),
            new("task_set_enabled", () => new { path, enabled = true }, observation =>
            {
                Assert.True(Field(Parse(observation), "Enabled").GetBoolean());
                Assert.True(scheduler.Enabled(path));
            }),
            new("task_run", () =>
            {
                runRequested = DateTime.Now.AddSeconds(-2);
                return new { path };
            }, observation =>
            {
                Assert.Contains("Requested a run", observation);
                scheduler.WaitForRun(path, runRequested, 0, token);
            }),
            new("task_delete", () => new { path }, observation =>
            {
                Assert.Contains("Deleted scheduled task", observation);
                Assert.False(scheduler.Exists(path));
            }),
            new("task_list", new { name = scheduler.Prefix }, observation => Assert.Empty(Parse(observation).EnumerateArray()))
        ], token);
    }

    [Fact]
    public async Task App_reads_the_actual_failure_history_for_one_task()
    {
        using var configuration = new EventLogConfiguration(SchedulerFixture.HistoryChannel);
        Assert.True(configuration.IsEnabled, "Enable All Tasks History in Task Scheduler before running this test.");
        using var scheduler = new SchedulerFixture();
        var name = scheduler.Name("history");
        var path = "";
        var runRequested = DateTime.MaxValue;
        var token = TestContext.Current.CancellationToken;

        await DesktopApp.RunAsync($"Run {name} and display its execution history.", [
            new("task_create", CreateArgs(name, "once", 7), observation => path = RegisteredPath(scheduler, name, observation)),
            new("task_run", () =>
            {
                runRequested = DateTime.Now.AddSeconds(-2);
                return new { path };
            }, observation =>
            {
                Assert.Contains("Requested a run", observation);
                scheduler.WaitForRun(path, runRequested, 7, token);
                scheduler.WaitForCompletionEvent(path, token);
            }),
            new("task_history", () => new { path, maxEvents = 20 }, observation =>
            {
                var history = Parse(observation);
                Assert.Equal(path, Field(history, "Path").GetString());
                var events = Field(history, "Events").EnumerateArray().ToArray();
                Assert.Equal(["RunEnded", "Failed", "Started"], events.Select(item => Field(item, "Status").GetString()));
                Assert.Equal(0x80070007u, Field(events[1], "Code").GetUInt32());
                Assert.False(string.IsNullOrWhiteSpace(Field(events[1], "InstanceId").GetString()));
                Assert.Single(events.Select(item => Field(item, "InstanceId").GetString()).Distinct());
            }),
            new("task_history", () => new { path, maxEvents = 1 }, observation =>
            {
                var latest = Assert.Single(Field(Parse(observation), "Events").EnumerateArray());
                Assert.Equal("RunEnded", Field(latest, "Status").GetString());
            }),
            new("task_delete", () => new { path }, observation =>
            {
                Assert.Contains("Deleted scheduled task", observation);
                Assert.False(scheduler.Exists(path));
            })
        ], token);
    }

    [Theory]
    [InlineData("daily", "ScheduleByDay")]
    [InlineData("weekly", "ScheduleByWeek")]
    [InlineData("logon", "LogonTrigger")]
    public async Task App_registers_each_recurring_trigger(string schedule, string expectedTrigger)
    {
        using var scheduler = new SchedulerFixture();
        var name = scheduler.Name(schedule);
        var path = "";
        var token = TestContext.Current.CancellationToken;

        await DesktopApp.RunAsync($"Create and inspect the {schedule} trigger for {name}.", [
            new("task_create", CreateArgs(name, schedule, 0), observation =>
            {
                path = RegisteredPath(scheduler, name, observation);
                var definition = XElement.Parse(scheduler.Xml(path));
                var ns = definition.Name.Namespace;
                Assert.NotEmpty(definition.Element(ns + "Triggers")!.Descendants(ns + expectedTrigger));
            }),
            new("task_get", () => new { path }, observation =>
                Assert.Contains(expectedTrigger, Field(Parse(observation), "Triggers").GetString())),
            new("task_create", CreateArgs(name, schedule, 0, description: "Duplicate registration"),
                observation => Assert.Contains("already exists", observation)),
            new("task_delete", () => new { path }, observation =>
            {
                Assert.Contains("Deleted scheduled task", observation);
                Assert.False(scheduler.Exists(path));
            })
        ], token);
    }

    private static object CreateArgs(string name, string schedule, int exitCode, string description = "") => new
    {
        name,
        schedule,
        start = DateTime.Now.AddHours(2).ToString("yyyy-MM-dd'T'HH:mm", CultureInfo.InvariantCulture),
        program = Path.Combine(Environment.SystemDirectory, "cmd.exe"),
        arguments = $"/d /c exit {exitCode}",
        description,
        days = schedule == "weekly" ? new[] { "Monday", "Friday" } : Array.Empty<string>()
    };

    private static string RegisteredPath(SchedulerFixture scheduler, string name, string observation)
    {
        var path = Field(Parse(observation), "Path").GetString();
        Assert.Contains(path, new[] { $@"\WindowsAxon\{name}", $@"\WindowsAxon - {name}" });
        Assert.True(scheduler.Exists(path!));

        return path!;
    }

    private static JsonElement Parse(string observation)
    {
        using var document = JsonDocument.Parse(observation);

        return document.RootElement.Clone();
    }

    private static JsonElement Field(JsonElement result, string name) => result.EnumerateObject()
        .Single(property => string.Equals(property.Name, name, StringComparison.OrdinalIgnoreCase)).Value;
}

internal sealed class SchedulerFixture : IDisposable
{
    internal const string HistoryChannel = "Microsoft-Windows-TaskScheduler/Operational";
    private readonly List<string> _names = [];
    private readonly dynamic _service;
    private readonly bool _hadFolder;

    public SchedulerFixture()
    {
        _service = Activator.CreateInstance(Type.GetTypeFromProgID("Schedule.Service", throwOnError: true)!)!;
        _service.Connect();
        _hadFolder = ManagedFolder() is not null;
    }

    public string Prefix { get; } = $"ScheduleIT-{Guid.NewGuid():N}"[..23];

    public string Name(string scenario)
    {
        var name = Prefix + "-" + scenario;
        _names.Add(name);

        return name;
    }

    public bool Exists(string path) => Find(path) is not null;

    public bool Enabled(string path) => (bool)RequireTask(path).Enabled;

    public string Xml(string path) => (string)RequireTask(path).Xml;

    public void WaitForRun(string path, DateTime requested, int code, CancellationToken token)
    {
        var wait = Stopwatch.StartNew();
        int result = 0;

        while (wait.Elapsed < TimeSpan.FromSeconds(15))
        {
            token.ThrowIfCancellationRequested();
            dynamic task = RequireTask(path);
            result = (int)task.LastTaskResult;

            if ((DateTime)task.LastRunTime >= requested && (int)task.State != 4 && result == code)
            {
                return;
            }

            token.WaitHandle.WaitOne(100);
        }

        throw new TimeoutException($"The real task {path} did not finish with exit code {code}. Last result: {result}.");
    }

    public void WaitForCompletionEvent(string path, CancellationToken token)
    {
        var query = new EventLogQuery(HistoryChannel, PathType.LogName,
            $"*[System[EventID=102] and EventData[Data[@Name='TaskName']=\"{path}\"]]");
        var wait = Stopwatch.StartNew();

        while (wait.Elapsed < TimeSpan.FromSeconds(10))
        {
            token.ThrowIfCancellationRequested();
            using var reader = new EventLogReader(query);
            using var completion = reader.ReadEvent();

            if (completion is not null)
            {
                return;
            }

            token.WaitHandle.WaitOne(100);
        }

        throw new TimeoutException($"Task Scheduler did not record a completion event for {path}.");
    }

    public void Dispose()
    {
        dynamic root = _service.GetFolder(@"\");
        dynamic? folder = ManagedFolder();

        foreach (var name in _names)
        {
            if (folder is not null)
            {
                DeleteFixtureTask(folder, name);
            }

            DeleteFixtureTask(root, "WindowsAxon - " + name);
        }

        if (!_hadFolder && folder is not null)
        {
            int tasks = folder.GetTasks(1).Count;
            int folders = folder.GetFolders(0).Count;

            if (tasks == 0 && folders == 0)
            {
                root.DeleteFolder("WindowsAxon", 0);
            }
        }
    }

    private dynamic? ManagedFolder()
    {
        try
        {
            return _service.GetFolder(@"\WindowsAxon");
        }
        catch (Exception exception) when (IsMissing(exception))
        {
            return null;
        }
    }

    private dynamic RequireTask(string path) => Find(path) ?? throw new InvalidOperationException($"Task {path} was not found.");

    private dynamic? Find(string path)
    {
        var delimiter = path.LastIndexOf('\\');

        try
        {
            return _service.GetFolder(delimiter == 0 ? @"\" : path[..delimiter]).GetTask(path[(delimiter + 1)..]);
        }
        catch (Exception exception) when (IsMissing(exception))
        {
            return null;
        }
    }

    private static void DeleteFixtureTask(dynamic folder, string name)
    {
        try
        {
            folder.DeleteTask(name, 0);
        }
        catch (Exception exception) when (IsMissing(exception))
        {
            // The scenario already deleted the fixture or never reached creation.
        }
    }

    private static bool IsMissing(Exception exception) => (uint)exception.HResult is 0x80070002 or 0x80070003;
}
