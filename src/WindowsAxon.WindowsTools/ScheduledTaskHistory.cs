using System.Diagnostics.Eventing.Reader;
using System.Globalization;
using System.Xml.Linq;

namespace WindowsAxon.WindowsTools;

public sealed class ScheduledTaskHistory(string dataFolder)
{
    private const string Channel = "Microsoft-Windows-TaskScheduler/Operational";
    private const string FailureEvents =
        "(EventID=101 or EventID=103 or EventID=128 or EventID=153 or EventID=201 or EventID=202 or EventID=203" +
        " or EventID=326 or EventID=327 or EventID=328 or EventID=329 or EventID=332 or EventID=333 or EventID=334)";
    private const string ExecutionEvents = "(" + FailureEvents + " or EventID=100 or EventID=102 or EventID=111)";
    private static readonly XNamespace EventNamespace = "http://schemas.microsoft.com/win/2004/08/events/event";

    private string BookmarkPath => Path.Combine(dataFolder, "scheduled-task-history.xml");

    internal Func<bool> ManagedTasksExist { get; init; } = ScheduledTaskTools.HasManagedTasks;

    internal static HistoryResult ReadRecent(string path, int maxEvents, CancellationToken cancellationToken)
    {
        if (maxEvents is < 1 or > 50)
        {
            throw new ArgumentOutOfRangeException(nameof(maxEvents), "Use a limit from 1 to 50.");
        }

        // Valid task paths cannot contain a double quote, so the XPath also accepts names with apostrophes.
        var query = new EventLogQuery(Channel, PathType.LogName,
            $"*[System[{ExecutionEvents}] and EventData[Data[@Name='TaskName']=\"{path}\"]]")
        {
            ReverseDirection = true
        };
        using var configuration = new EventLogConfiguration(Channel);
        using var reader = new EventLogReader(query);
        List<HistoryEvent> events = [];

        while (events.Count < maxEvents)
        {
            cancellationToken.ThrowIfCancellationRequested();
            using var record = reader.ReadEvent();

            if (record is null)
            {
                break;
            }

            if (record.TimeCreated is { } time && ReadHistoryEvent(record.ToXml(), time, path) is { } historyEvent)
            {
                events.Add(historyEvent);
            }
        }

        var warning = configuration.IsEnabled ? null : "Task Scheduler history is off. Only previously recorded events can be shown.";

        return new(path, events, warning);
    }

    public CheckResult Check(CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();

        if (!ManagedTasksExist())
        {
            return new([], null, null);
        }

        using var configuration = new EventLogConfiguration(Channel);

        if (!configuration.IsEnabled)
        {
            return new([], null, "Task Scheduler history is off. Enable All Tasks History in Task Scheduler to receive failure notifications.");
        }

        var query = new EventLogQuery(Channel, PathType.LogName, $"*[System[{FailureEvents}]]");
        var bookmark = File.Exists(BookmarkPath) ? File.ReadAllText(BookmarkPath) : "";

        try
        {
            return Read(query, bookmark, cancellationToken);
        }
        catch (EventLogReadingException) when (bookmark.Length > 0)
        {
            // Clearing or rotating the log can remove the bookmarked record.
            var retained = Read(query, "", cancellationToken);

            return retained with { Bookmark = retained.Bookmark ?? "" };
        }
    }

    private static CheckResult Read(EventLogQuery query, string bookmark, CancellationToken cancellationToken)
    {
        List<Failure> failures = [];
        string? last = null;
        using var reader = new EventLogReader(query);

        if (bookmark.Length > 0)
        {
            reader.Seek(new EventBookmark(bookmark));
        }

        while (!cancellationToken.IsCancellationRequested && reader.ReadEvent() is { } record)
        {
            using (record)
            {
                var current = record.Bookmark.BookmarkXml;

                if (current == bookmark)
                {
                    continue;
                }

                if (record.TimeCreated is { } time && ReadFailure(record.ToXml(), time) is { } failure)
                {
                    failures.Add(failure);
                }

                last = current;
            }
        }

        cancellationToken.ThrowIfCancellationRequested();

        return new(failures, last, null);
    }

    public void SaveBookmark(string bookmark)
    {
        Directory.CreateDirectory(dataFolder);
        var pending = BookmarkPath + ".tmp";
        File.WriteAllText(pending, bookmark);
        File.Move(pending, BookmarkPath, overwrite: true);
    }

    internal static Failure? ReadFailure(string xml, DateTime time)
    {
        if (ParseEvent(xml) is not { } taskEvent || !ScheduledTaskTools.IsManagedPath(taskEvent.Path))
        {
            return null;
        }

        var reason = FailureReason(taskEvent);

        return reason is null ? null : new(taskEvent.Path, time, taskEvent.Code, reason);
    }

    internal static HistoryEvent? ReadHistoryEvent(string xml, DateTime time, string path)
    {
        if (ParseEvent(xml) is not { } taskEvent || !string.Equals(path, taskEvent.Path, StringComparison.OrdinalIgnoreCase))
        {
            return null;
        }

        var reason = FailureReason(taskEvent);

        if (reason is not null)
        {
            return new(taskEvent.Id, time, taskEvent.InstanceId, "Failed", taskEvent.Code, reason);
        }

        var status = taskEvent.Id switch
        {
            100 => "Started",
            102 => "RunEnded",
            111 => "Stopped",
            201 when taskEvent.Code == 0 => "ActionSucceeded",
            201 => "ActionCompleted",
            _ => null
        };

        return status is null ? null : new(taskEvent.Id, time, taskEvent.InstanceId, status, taskEvent.Code, null);
    }

    private static TaskEvent? ParseEvent(string xml)
    {
        var root = XElement.Parse(xml);
        var id = (int?)root.Element(EventNamespace + "System")?.Element(EventNamespace + "EventID");
        var data = root.Element(EventNamespace + "EventData")?.Elements(EventNamespace + "Data") ?? [];
        string? Value(string name) => data.FirstOrDefault(field => (string?)field.Attribute("Name") == name)?.Value;

        if (id is null || Value("TaskName") is not { } path)
        {
            return null;
        }

        var hasCode = uint.TryParse(Value("ResultCode"), CultureInfo.InvariantCulture, out var code);

        return new(id.Value, path, Value("TaskInstanceId") ?? Value("InstanceId"), hasCode ? code : null, Value("ActionName"));
    }

    private static string? FailureReason(TaskEvent taskEvent) => taskEvent.Id switch
    {
        101 or 103 => "Task Scheduler could not start the task.",
        128 => "The task passed its scheduled end time.",
        153 => "The task missed its scheduled time.",
        201 when IsPowerShellPolicyBlocked(taskEvent.Code)
                 && Path.GetFileName(taskEvent.Action)?.Equals("powershell.exe", StringComparison.OrdinalIgnoreCase) == true =>
            "An administrator PowerShell policy blocked the script.",
        201 when taskEvent.Code is not (null or 0) => "The program returned an error.",
        202 => "Task Scheduler could not complete the action.",
        203 => "Task Scheduler could not launch the action.",
        326 or 327 => "Battery conditions prevented the task from running.",
        328 => "The computer was no longer idle.",
        329 => "The task exceeded its time limit.",
        332 => "The task's user was not signed in.",
        333 or 334 => "The Windows session did not allow the task to run.",
        _ => null
    };

    // Task Scheduler can record a nonzero process exit code as a Win32 HRESULT.
    private static bool IsPowerShellPolicyBlocked(uint? code) => code == ScheduledTaskTools.PowerShellPolicyBlocked
        || code == (0x80070000u | (ScheduledTaskTools.PowerShellPolicyBlocked & 0xffffu));

    private sealed record TaskEvent(int Id, string Path, string? InstanceId, uint? Code, string? Action);

    public sealed record HistoryResult(string Path, IReadOnlyList<HistoryEvent> Events, string? Warning);

    public sealed record HistoryEvent(int EventId, DateTime Time, string? InstanceId, string Status, uint? Code, string? Detail);

    public sealed record CheckResult(IReadOnlyList<Failure> Failures, string? Bookmark, string? Warning);

    public sealed record Failure(string Path, DateTime Time, uint? Code, string Reason)
    {
        public string Message => $"{Path} failed at {Time:g}. {Reason}" +
            (Code is { } code ? $" Code: 0x{code:X8}." : "");
    }
}
