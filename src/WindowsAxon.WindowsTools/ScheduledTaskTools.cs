using System.ComponentModel;
using System.Globalization;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Text.Json;
using System.Xml.Linq;
using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Tools;
using WindowsAxon.Agent.Undo;

namespace WindowsAxon.WindowsTools;

public sealed class ScheduledTaskTools(UndoJournal journal, ScriptTools scripts, string dataFolder, string session)
    : IUndoRestorer, IApprovalRule
{
    private const string Group = "schedule_tasks";
    private const string TaskFolder = @"\WindowsAxon";
    private const string RootPrefix = "WindowsAxon - ";
    private const int TaskCreate = 2;
    private const int TaskUpdate = 4;
    private const int IgnoreRegistrationTriggers = 0x20;
    private const int InteractiveToken = 3;
    private const int IncludeHidden = 1;
    private const int AccessDenied = unchecked((int)0x80070005);
    private const int AlreadyExists = unchecked((int)0x800700B7);
    internal const uint PowerShellPolicyBlocked = 0x57A01;

    private static readonly XNamespace TaskNamespace = "http://schemas.microsoft.com/windows/2004/02/mit/task";
    private static readonly Lock ChangeLock = new();
    private static readonly string[] StartFormats = ["yyyy-MM-dd'T'HH:mm", "yyyy-MM-dd'T'HH:mm:ss"];
    private static readonly string[] TimeFormats = ["HH:mm", "HH:mm:ss"];

    public string Kind => "scheduled_task";

    [Tool("task_list", Group,
          "List up to 50 WindowsAxon scheduled tasks with status and run times. Set includeOtherTasks only when the user asks for other tasks. Set includeMicrosoft to include tasks under the Microsoft folder.")]
    public IReadOnlyList<TaskStatus> List(string name = "", bool includeMicrosoft = false, bool includeOtherTasks = false) =>
        ListTasks(name, includeMicrosoft, includeOtherTasks, limit: 50);

    internal static bool HasManagedTasks() => ListTasks("", includeMicrosoft: false, includeOtherTasks: false, limit: 1).Count > 0;

    private static IReadOnlyList<TaskStatus> ListTasks(string name, bool includeMicrosoft, bool includeOtherTasks, int limit)
    {
        dynamic service = Connect();
        dynamic root = service.GetFolder(@"\");
        List<TaskStatus> results = [];

        if (includeOtherTasks)
        {
            Collect(root, results, name, includeMicrosoft, includeOther: true, recurse: true, limit: limit);
        }
        else
        {
            if (OpenFolder(service, TaskFolder) is { } folder)
            {
                Collect(folder, results, name, includeMicrosoft: false, includeOther: false, recurse: true, limit: limit);
            }

            if (results.Count < limit)
            {
                Collect(root, results, name, includeMicrosoft: false, includeOther: false, recurse: false, limit: limit);
            }
        }

        return results;
    }

    [Tool("task_get", Group,
          "Read one scheduled task by the full path from task_list. Returns triggers, actions, principal and an XML preview. Set includeOtherTasks only when the user asks for a task created outside WindowsAxon.")]
    public object Get(string path, bool includeOtherTasks = false)
    {
        path = ValidatePath(path, managedOnly: !includeOtherTasks);
        dynamic task = GetRegisteredTask(path);
        string xml = task.Xml;
        var definition = XElement.Parse(xml);

        return new
        {
            Status = StatusOf(task),
            Triggers = definition.Element(TaskNamespace + "Triggers")?.ToString(),
            Actions = definition.Element(TaskNamespace + "Actions")?.ToString(),
            Principal = definition.Element(TaskNamespace + "Principals")?.ToString(),
            Xml = xml[..Math.Min(xml.Length, 4000)]
        };
    }

    [Tool("task_history", Group,
          "Read the newest execution events for one scheduled task by its full path. Shows starts, outcomes and error codes. Set includeOtherTasks only when the user asks for a task created outside WindowsAxon.")]
    public ScheduledTaskHistory.HistoryResult History(string path,
                                                       int maxEvents = 20,
                                                       bool includeOtherTasks = false,
                                                       CancellationToken cancellationToken = default)
    {
        path = ValidatePath(path, managedOnly: !includeOtherTasks);

        return ScheduledTaskHistory.ReadRecent(path, maxEvents, cancellationToken);
    }

    [Tool("task_create", Group,
          "Create a WindowsAxon scheduled task for the current signed-in user. Choose once, daily, weekly or logon. Supply an absolute program path or a scriptId from script_create in this conversation. A task with the same name is rejected. Supports undo.",
          RiskLevel.Danger, policyDriven: true)]
    public TaskStatus Create(string name,
                             [Description("once, daily, weekly, or logon.")] string schedule,
                             [Description("Local computer time, yyyy-MM-ddTHH:mm. Daily and weekly also accept HH:mm. Optional for logon.")] string start = "",
                             string program = "",
                             string arguments = "",
                             string workingDirectory = "",
                             string scriptId = "",
                             [Description("Full English weekday names. Required for weekly.")] string[]? days = null,
                             [Description("Days between daily runs.")] int everyDays = 1,
                             string description = "")
    {
        ValidateName(name);
        var sid = CurrentUserSid();
        var trigger = BuildTrigger(schedule, start, days, everyDays, sid);

        lock (ChangeLock)
        {
            dynamic service = Connect();
            dynamic root = service.GetFolder(@"\");
            var folder = OpenFolder(service, TaskFolder);
            string rootName = RootPrefix + name;

            if (FindTask(root, rootName) is not null || (folder is not null && FindTask(folder, name) is not null))
            {
                throw new InvalidOperationException($"A scheduled task named '{name}' already exists.");
            }

            var action = ResolveAction(name, program, arguments, workingDirectory, scriptId);
            var xml = BuildDefinition(sid, description, trigger, action.Command, action.Arguments, action.WorkingDirectory);
            folder ??= CreateFolder(root);
            dynamic targetFolder = folder ?? root;
            string targetName = folder is null ? rootName : name;
            dynamic registered = targetFolder.RegisterTask(targetName, xml, TaskCreate, null, null, InteractiveToken, null);
            TaskStatus status = StatusOf(registered);
            journal.Record(session, Kind, "task_create", status.Path, null, (string)registered.Xml);

            return status;
        }
    }

    [Tool("task_delete", Group,
          "Delete a WindowsAxon scheduled task by its full path. Supports undo.", RiskLevel.Danger)]
    public string Delete(string path)
    {
        path = ValidatePath(path);

        lock (ChangeLock)
        {
            var (folder, name) = OpenTaskFolder(path);
            dynamic task = FindTask(folder, name) ?? throw TaskNotFound(path);
            string previous = task.Xml;
            string registeredPath = task.Path;
            folder.DeleteTask(name, 0);
            journal.Record(session, Kind, "task_delete", registeredPath, previous, null);

            return $"Deleted scheduled task {registeredPath}.";
        }
    }

    [Tool("task_set_enabled", Group,
          "Enable or disable a WindowsAxon scheduled task by its full path. Supports undo.", RiskLevel.Change)]
    public TaskStatus SetEnabled(string path, bool enabled)
    {
        path = ValidatePath(path);

        lock (ChangeLock)
        {
            dynamic task = GetRegisteredTask(path);

            if ((bool)task.Enabled != enabled)
            {
                string previous = task.Xml;
                task.Enabled = enabled;
                task = GetRegisteredTask(path);
                journal.Record(session, Kind, "task_set_enabled", (string)task.Path, previous, (string)task.Xml);
            }

            return StatusOf(task);
        }
    }

    [Tool("task_run", Group,
          "Request one immediate run of a WindowsAxon scheduled task by its full path. Reports the request, not whether the task succeeded. No undo.", RiskLevel.Change)]
    public string Run(string path)
    {
        dynamic task = GetRegisteredTask(ValidatePath(path));
        task.Run(null);

        return $"Requested a run of scheduled task {(string)task.Path}.";
    }

    public string? ReadCurrent(string target)
    {
        var (folderPath, name) = SplitPath(ValidatePath(target));
        object? folder = OpenFolder(Connect(), folderPath);
        dynamic? task = folder is null ? null : FindTask(folder, name);

        return task is null ? null : (string)task.Xml;
    }

    public void Restore(string target, string? previousValue)
    {
        var path = ValidatePath(target);
        lock (ChangeLock)
        {
            var (folder, name) = OpenTaskFolder(path);
            object? current = FindTask(folder, name);

            if (previousValue is null)
            {
                if (current is not null)
                {
                    folder.DeleteTask(name, 0);
                }

                return;
            }

            var principal = XElement.Parse(previousValue)
                .Element(TaskNamespace + "Principals")?.Element(TaskNamespace + "Principal");
            string sid = CurrentUserSid();

            if (principal is null || (string?)principal.Element(TaskNamespace + "UserId") != sid
                || (string?)principal.Element(TaskNamespace + "LogonType") != "InteractiveToken"
                || (string?)principal.Element(TaskNamespace + "RunLevel") == "HighestAvailable")
            {
                throw new InvalidOperationException("Undo can only restore a task that runs with the current user's limited privileges.");
            }

            var flags = (current is null ? TaskCreate : TaskUpdate) | IgnoreRegistrationTriggers;
            folder.RegisterTask(name, previousValue, flags, sid, null, InteractiveToken, null);
        }
    }

    public bool AppliesTo(string toolName) => toolName is "task_create" or "task_delete";

    public ApprovalDecision Decide(FunctionCallContent call)
    {
        if (call.Name == "task_delete")
        {
            return new(ApprovalOutcome.Ask, false, $"Delete the scheduled task {Arg(call, "path")}? This can be undone.");
        }

        var start = Arg(call, "start");
        var trigger = Arg(call, "schedule") switch
        {
            "once" => $"once at {start} local time",
            "daily" => Arg(call, "everyDays", "1") == "1"
                ? $"every day at {start} local time"
                : $"every {Arg(call, "everyDays")} days at {start} local time",
            "weekly" => $"weekly on {Arg(call, "days")} at {start} local time",
            "logon" => start.Length == 0 ? "at sign-in" : $"at sign-in from {start} local time",
            var other => other
        };
        var scriptId = Arg(call, "scriptId");
        string action;

        if (scriptId.Length > 0)
        {
            action = scripts.TryReadScheduledScriptForApproval(scriptId) is { } script
                ? $"Review the complete {script.Language} script:\n{Encoding.UTF8.GetString(script.Bytes)}"
                : "The script draft could not be verified.";
        }
        else
        {
            action = $"Program: {Arg(call, "program")}\nArguments: {Arg(call, "arguments")}";
        }

        var workingDirectory = Arg(call, "workingDirectory");

        if (workingDirectory.Length > 0)
        {
            action += $"\nWorking directory: {workingDirectory}";
        }

        return new(ApprovalOutcome.Ask, false,
                   $"Create the scheduled task {Arg(call, "name")} to run {trigger} with your account.\n{action}");
    }

    internal static bool IsManagedPath(string path)
    {
        var separator = path.LastIndexOf('\\');

        return separator > 0 && path.StartsWith(TaskFolder + "\\", StringComparison.OrdinalIgnoreCase)
            || separator == 0 && path.StartsWith("\\" + RootPrefix, StringComparison.OrdinalIgnoreCase);
    }

    internal static string ValidatePath(string path, bool managedOnly = true)
    {
        if (string.IsNullOrWhiteSpace(path) || path[0] != '\\')
        {
            throw new ArgumentException("Use an absolute Task Scheduler path.", nameof(path));
        }

        foreach (var part in path[1..].Split('\\'))
        {
            ValidateName(part);
        }

        if (managedOnly && !IsManagedPath(path))
        {
            throw new ArgumentException("This operation only accepts WindowsAxon scheduled tasks.", nameof(path));
        }

        return path;
    }

    internal static XElement BuildTrigger(string schedule, string start, string[]? days, int everyDays, string sid)
    {
        if (schedule is not ("once" or "daily" or "weekly" or "logon"))
        {
            throw new ArgumentException("schedule must be once, daily, weekly, or logon.", nameof(schedule));
        }

        XElement? boundary = null;

        if (schedule != "logon" || start.Length > 0)
        {
            DateTime local;

            if (schedule is "daily" or "weekly"
                && TimeOnly.TryParseExact(start, TimeFormats, CultureInfo.InvariantCulture, DateTimeStyles.None, out var time))
            {
                local = DateOnly.FromDateTime(DateTime.Today).ToDateTime(time);
            }
            else if (!DateTime.TryParseExact(start, StartFormats, CultureInfo.InvariantCulture, DateTimeStyles.None, out local))
            {
                throw new ArgumentException("Use a valid local start time in yyyy-MM-ddTHH:mm format.", nameof(start));
            }

            if (TimeZoneInfo.Local.IsInvalidTime(local))
            {
                throw new ArgumentException("The start time falls in a daylight saving time gap.", nameof(start));
            }

            boundary = Element("StartBoundary", local.ToString("yyyy-MM-dd'T'HH:mm:ss", CultureInfo.InvariantCulture));
        }

        return schedule switch
        {
            "once" => Element("TimeTrigger", boundary),
            "daily" when everyDays is >= 1 and <= 365 =>
                Element("CalendarTrigger", boundary, Element("ScheduleByDay", Element("DaysInterval", everyDays))),
            "daily" => throw new ArgumentOutOfRangeException(nameof(everyDays), "Use a daily interval from 1 to 365."),
            "weekly" => Element("CalendarTrigger", boundary, Element("ScheduleByWeek",
                Element("WeeksInterval", 1), Element("DaysOfWeek", Weekdays(days)))),
            _ => Element("LogonTrigger", boundary, Element("UserId", sid))
        };
    }

    private static IEnumerable<XElement> Weekdays(string[]? days)
    {
        var names = Enum.GetNames<DayOfWeek>();
        var selected = (days ?? []).ToHashSet(StringComparer.OrdinalIgnoreCase);

        if (selected.Count == 0 || selected.Except(names, StringComparer.OrdinalIgnoreCase).Any())
        {
            throw new ArgumentException("Provide at least one full English weekday name.", nameof(days));
        }

        return names.Where(selected.Contains).Select(name => Element(name));
    }

    private static string BuildDefinition(string sid, string description, XElement trigger, string command,
                                          string arguments, string workingDirectory) =>
        Element("Task", new XAttribute("version", "1.2"),
                Element("RegistrationInfo", Element("Description", description), Element("Source", "WindowsAxon")),
                Element("Triggers", trigger),
                Element("Principals", Element("Principal", new XAttribute("id", "Author"),
                    Element("UserId", sid), Element("LogonType", "InteractiveToken"), Element("RunLevel", "LeastPrivilege"))),
                Element("Settings", Element("MultipleInstancesPolicy", "IgnoreNew"),
                    Element("DisallowStartIfOnBatteries", false), Element("StopIfGoingOnBatteries", false)),
                Element("Actions", new XAttribute("Context", "Author"),
                    Element("Exec", Element("Command", command),
                        arguments.Length == 0 ? null : Element("Arguments", arguments),
                        workingDirectory.Length == 0 ? null : Element("WorkingDirectory", workingDirectory))))
        .ToString();

    private static XElement Element(string name, params object?[] content) => new(TaskNamespace + name, content);

    private (string Command, string Arguments, string WorkingDirectory) ResolveAction(string name, string program,
        string arguments, string workingDirectory, string scriptId)
    {
        if (string.IsNullOrWhiteSpace(program) == string.IsNullOrWhiteSpace(scriptId))
        {
            throw new ArgumentException("Supply exactly one of program or scriptId.");
        }

        if (workingDirectory.Length > 0 && !Path.IsPathFullyQualified(workingDirectory))
        {
            throw new ArgumentException("Use an absolute working directory.", nameof(workingDirectory));
        }

        if (scriptId.Length == 0)
        {
            if (!Path.IsPathFullyQualified(program))
            {
                throw new ArgumentException("Use an absolute program path.", nameof(program));
            }

            return (program, arguments, workingDirectory);
        }

        if (arguments.Length > 0)
        {
            throw new ArgumentException("Arguments are supported only with program.", nameof(arguments));
        }

        var script = scripts.ReadScheduledScript(scriptId);
        var powershell = script.Language == "powershell";
        string command;

        if (powershell)
        {
            ScriptTools.CheckPowerShellPolicy();
            command = Path.Combine(Environment.SystemDirectory, "WindowsPowerShell", "v1.0", "powershell.exe");
        }
        else
        {
            command = scripts.ScheduledPython();
        }

        var directory = Path.Combine(dataFolder, "scheduled");
        var path = SaveScript(directory, name, powershell ? ".ps1" : ".py", script.Hash, script.Bytes);
        var commandLine = powershell ? PowerShellArguments(path, script.Hash) : PythonArguments(path, script.Hash);

        return (command, commandLine, workingDirectory.Length > 0 ? workingDirectory : directory);
    }

    internal static string SaveScript(string directory, string name, string extension, string hash, byte[] bytes)
    {
        Directory.CreateDirectory(directory);
        var path = Path.Combine(directory, $"{name}-{hash[..8]}{extension}");

        if (!File.Exists(path))
        {
            using var file = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None);
            file.Write(bytes);
        }
        else if (Convert.ToHexString(SHA256.HashData(File.ReadAllBytes(path))) != hash)
        {
            throw new InvalidOperationException("The scheduled script copy was modified. Choose a different task name.");
        }

        return path;
    }

    internal static string PowerShellArguments(string path, string hash)
    {
        var literal = path.Replace("'", "''", StringComparison.Ordinal);
        var command = $$"""
            $ErrorActionPreference = 'Stop'
            try {
                foreach ($root in 'LocalMachine', 'CurrentUser') {
                    $registry = [Microsoft.Win32.Registry].GetField($root).GetValue($null)
                    $key = $registry.OpenSubKey('{{ScriptTools.PowerShellPolicyPath}}')
                    if ($null -ne $key) {
                        try {
                            if ($null -ne $key.GetValue('ExecutionPolicy') -or $null -ne $key.GetValue('EnableScripts')) {
                                exit {{PowerShellPolicyBlocked}}
                            }
                        } finally { $key.Dispose() }
                    }
                }
                $bytes = [IO.File]::ReadAllBytes('{{literal}}')
                $sha = [Security.Cryptography.SHA256]::Create()
                try {
                    $actual = [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '')
                } finally { $sha.Dispose() }
                if ($actual -ne '{{hash}}') { throw 'The approved script was modified.' }
                & ([scriptblock]::Create([Text.Encoding]::UTF8.GetString($bytes)))
                if ($LASTEXITCODE) { exit $LASTEXITCODE }
            } catch { [Console]::Error.WriteLine($_); exit 1 }
            """;

        return "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand "
            + Convert.ToBase64String(Encoding.Unicode.GetBytes(command));
    }

    internal static string PythonArguments(string path, string hash)
    {
        const string launcher = """
            import hashlib
            import pathlib
            import sys
            import types

            path, expected = sys.argv[1:]
            source = pathlib.Path(path).read_bytes()
            if hashlib.sha256(source).hexdigest() != expected.lower():
                sys.exit('The approved script was modified.')

            sys.argv[:] = [path]
            main = types.ModuleType('__main__')
            main.__file__ = path
            main.__cached__ = None
            sys.modules['__main__'] = main
            exec(compile(source, path, 'exec'), main.__dict__)
            """;

        return $"-I -X utf8 -c \"{launcher}\" \"{path}\" {hash}";
    }

    private static void ValidateName(string name)
    {
        if (string.IsNullOrWhiteSpace(name) || name != name.Trim() || name is "." or ".."
            || name.EndsWith('.') || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
        {
            throw new ArgumentException("Use a task name without path separators, traversal, or leading/trailing whitespace or dots.", nameof(name));
        }
    }

    private static dynamic Connect()
    {
        var type = Type.GetTypeFromProgID("Schedule.Service", throwOnError: true)!;
        dynamic service = Activator.CreateInstance(type)!;
        service.Connect();

        return service;
    }

    private static object? OpenFolder(dynamic service, string path)
    {
        try
        {
            return service.GetFolder(path);
        }
        catch (Exception ex) when (IsMissing(ex))
        {
            return null;
        }
    }

    private static object? CreateFolder(dynamic root)
    {
        try
        {
            return root.CreateFolder(TaskFolder[1..], null);
        }
        catch (Exception ex) when (ex.HResult == AccessDenied)
        {
            return null;
        }
        catch (Exception ex) when (ex.HResult == AlreadyExists)
        {
            return root.GetFolder(TaskFolder);
        }
    }

    private static object? FindTask(dynamic folder, string name)
    {
        try
        {
            return folder.GetTask(name);
        }
        catch (Exception ex) when (IsMissing(ex))
        {
            return null;
        }
    }

    private static (dynamic Folder, string Name) OpenTaskFolder(string path)
    {
        var (folder, name) = SplitPath(path);

        return (OpenFolder(Connect(), folder) ?? throw TaskNotFound(path), name);
    }

    private static (string Folder, string Name) SplitPath(string path)
    {
        var separator = path.LastIndexOf('\\');

        return (separator == 0 ? @"\" : path[..separator], path[(separator + 1)..]);
    }

    private static dynamic GetRegisteredTask(string path)
    {
        var (folder, name) = OpenTaskFolder(path);

        return FindTask(folder, name) ?? throw TaskNotFound(path);
    }

    private static InvalidOperationException TaskNotFound(string path) => new($"Scheduled task '{path}' was not found.");

    private static bool IsMissing(Exception ex) => (uint)ex.HResult is 0x80070002 or 0x80070003;

    private static string CurrentUserSid()
    {
        using var identity = WindowsIdentity.GetCurrent();

        return identity.User!.Value;
    }

    private static string Arg(FunctionCallContent call, string name, string fallback = "")
    {
        if (call.Arguments?.TryGetValue(name, out var value) != true)
        {
            return fallback;
        }

        return value switch
        {
            JsonElement { ValueKind: JsonValueKind.Array } array => string.Join(", ", array.EnumerateArray()),
            IEnumerable<string> strings => string.Join(", ", strings),
            _ => value?.ToString() ?? fallback
        };
    }

    private static void Collect(dynamic folder, List<TaskStatus> results, string name, bool includeMicrosoft,
                                bool includeOther, bool recurse, int limit)
    {
        dynamic tasks = folder.GetTasks(IncludeHidden);

        for (var index = 1; index <= (int)tasks.Count && results.Count < limit; index++)
        {
            dynamic task = tasks.Item(index);

            if ((includeOther || IsManagedPath((string)task.Path))
                && ((string)task.Name).Contains(name, StringComparison.OrdinalIgnoreCase))
            {
                results.Add(StatusOf(task));
            }
        }

        if (!recurse || results.Count == limit)
        {
            return;
        }

        dynamic folders = folder.GetFolders(0);

        for (var index = 1; index <= (int)folders.Count && results.Count < limit; index++)
        {
            dynamic child = folders.Item(index);

            if (includeMicrosoft || !string.Equals((string)child.Path, @"\Microsoft", StringComparison.OrdinalIgnoreCase))
            {
                try
                {
                    Collect(child, results, name, includeMicrosoft, includeOther, recurse: true, limit: limit);
                }
                catch (Exception ex) when (ex.HResult == AccessDenied)
                {
                    // Some system folders are visible but cannot be enumerated by the current user.
                    System.Diagnostics.Debug.WriteLine(ex.Message);
                }
            }
        }
    }

    private static TaskStatus StatusOf(dynamic task) => new((string)task.Path, ((ScheduledTaskState)(int)task.State).ToString(),
        (bool)task.Enabled, TaskTime((DateTime)task.LastRunTime), (int)task.LastTaskResult, TaskTime((DateTime)task.NextRunTime));

    private static DateTime? TaskTime(DateTime value) => value.Year <= 1900 ? null : value;

    private enum ScheduledTaskState
    {
        Unknown,
        Disabled,
        Queued,
        Ready,
        Running
    }

    public sealed record TaskStatus(string Path, string State, bool Enabled, DateTime? LastRunTime,
                                    int LastTaskResult, DateTime? NextRunTime);
}
