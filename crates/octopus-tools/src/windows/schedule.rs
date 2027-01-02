use super::{Apartment, undo::Journal};
use crate::{CHANGE, DANGER, READ, ToolResult, ToolSet, error, files::absolute, json_result};
use jiff::{
    Timestamp,
    civil::{DateTime, Time},
    tz::{AmbiguousOffset, TimeZone},
};
use octopus_core::approval::{ApprovalRule, Decision, ToolCall};
use quick_xml::escape::escape;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{mem::size_of, path::Path};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND, HANDLE, HLOCAL, LocalFree, SYSTEMTIME, VARIANT_FALSE,
            VARIANT_TRUE,
        },
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance},
            TaskScheduler::{
                IRegisteredTask, ITaskFolder, ITaskService, TASK_CREATE, TASK_ENUM_HIDDEN,
                TASK_IGNORE_REGISTRATION_TRIGGERS, TASK_LOGON_INTERACTIVE_TOKEN, TASK_UPDATE,
                TaskScheduler,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
            Variant::{VARIANT, VariantClear, VariantTimeToSystemTime},
        },
    },
    core::{BSTR, HRESULT, PWSTR},
};

mod history;
pub use history::{TaskAlerts, alerts as task_alerts};
#[cfg(test)]
mod script_flow;
mod scripts;
pub use scripts::ScheduledScripts;
pub(crate) use scripts::ScriptAuthor;
pub(super) use scripts::{check_powershell_policy, powershell_program};

const FOLDER: &str = r"\WindowsAxon";
const ROOT_PREFIX: &str = "WindowsAxon - ";
const NS: &str = "http://schemas.microsoft.com/windows/2004/02/mit/task";

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ListArgs {
    #[serde(default)]
    name: String,
    #[serde(default)]
    include_microsoft: bool,
    #[serde(default)]
    include_other_tasks: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GetArgs {
    path: String,
    #[serde(default)]
    include_other_tasks: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CreateArgs {
    name: String,
    schedule: String,
    #[serde(default)]
    start: String,
    #[serde(default)]
    program: String,
    #[serde(default)]
    arguments: String,
    #[serde(default)]
    working_directory: String,
    #[serde(default)]
    script_id: String,
    days: Option<Vec<String>>,
    #[serde(default = "one")]
    every_days: u16,
    #[serde(default)]
    description: String,
}

fn one() -> u16 {
    1
}

#[derive(Deserialize, JsonSchema)]
struct PathArgs {
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct EnableArgs {
    path: String,
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    path: String,
    state: &'static str,
    enabled: bool,
    last_run_time: Option<String>,
    last_task_result: i32,
    next_run_time: Option<String>,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal, scripts: ScheduledScripts) {
    scripts::register(set, journal.clone(), scripts.clone());
    set.sync(
        "task_list",
        "List up to 50 scheduled tasks. Defaults to WindowsAxon tasks.",
        READ,
        list,
    );
    set.sync(
        "task_get",
        "Read one scheduled task, including the triggers, actions, principal and XML preview.",
        READ,
        get,
    );
    history::register(set);
    let log = journal.clone();
    set.sync("task_create", "Create a WindowsAxon scheduled task for the signed-in user using an absolute program path or a script draft ID. Supports undo.", crate::ToolRisk { policy_driven: true, ..DANGER },
        move |args: CreateArgs| create(args, &log, &scripts));
    let log = journal.clone();
    set.sync(
        "task_delete",
        "Delete a WindowsAxon scheduled task. Supports undo.",
        DANGER,
        move |args: PathArgs| delete(args, &log),
    );
    set.sync(
        "task_set_enabled",
        "Enable or disable a WindowsAxon scheduled task. Supports undo.",
        CHANGE,
        move |args: EnableArgs| set_enabled(args, &journal),
    );
    set.sync(
        "task_run",
        "Request one immediate run of a WindowsAxon scheduled task.",
        CHANGE,
        run,
    );
}

pub(crate) struct ScheduleRule(pub ScheduledScripts);

impl ApprovalRule for ScheduleRule {
    fn applies_to(&self, name: &str) -> bool {
        matches!(
            name,
            "task_create"
                | "task_delete"
                | "script_run"
                | "python_ensure"
                | "python_install_package"
        )
    }

    fn requires_explicit_approval(&self, call: &ToolCall) -> bool {
        call.name == "script_run" && call.arguments.get("elevated") == Some(&Value::Bool(true))
    }

    fn decide(&self, call: &ToolCall) -> Decision {
        let arg = |name| {
            call.arguments
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        let note = if call.name == "script_run" {
            self.0
                .review(arg("id"))
                .unwrap_or_else(|| "Create and verify the script before running it.".into())
        } else if call.name == "python_ensure" {
            "Create the isolated Python environment. If needed, install Python.Python.3.14 for this user.".into()
        } else if call.name == "python_install_package" {
            format!(
                "Install {} into the WindowsAxon Python environment.",
                arg("name")
            )
        } else if call.name == "task_delete" {
            format!(
                "Delete the scheduled task {}? This can be undone.",
                arg("path")
            )
        } else {
            let start = arg("start");
            let days = call
                .arguments
                .get("days")
                .and_then(Value::as_array)
                .map(|days| {
                    days.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let interval = call
                .arguments
                .get("everyDays")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let trigger = match arg("schedule") {
                "once" => format!("once at {start} local time"),
                "daily" if interval == 1 => format!("every day at {start} local time"),
                "daily" => format!("every {interval} days at {start} local time"),
                "weekly" => format!("weekly on {days} at {start} local time"),
                "logon" if start.is_empty() => "at sign-in".into(),
                "logon" => format!("at sign-in from {start} local time"),
                schedule => schedule.into(),
            };
            let mut action = format!(
                "Program: {}\nArguments: {}",
                arg("program"),
                arg("arguments")
            );
            if !arg("scriptId").is_empty() {
                action = self
                    .0
                    .review(arg("scriptId"))
                    .unwrap_or_else(|| "The script draft could not be verified.".into());
            }
            if !arg("workingDirectory").is_empty() {
                action.push_str(&format!("\nWorking directory: {}", arg("workingDirectory")));
            }
            format!(
                "Create the scheduled task {} to run {trigger} with your account.\n{action}",
                arg("name")
            )
        };
        Decision {
            note: Some(note),
            ..Decision::ASK
        }
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name != name.trim()
        || name.ends_with('.')
        || name.chars().any(|ch| {
            ch < ' ' || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return Err("Use a task name without path separators, traversal, or leading/trailing whitespace or dots.".into());
    }
    Ok(())
}

fn managed(path: &str) -> bool {
    let Some(suffix) = path.strip_prefix('\\') else {
        return false;
    };
    if let Some((folder, _)) = suffix.split_once('\\') {
        folder.eq_ignore_ascii_case(&FOLDER[1..])
    } else {
        suffix
            .get(..ROOT_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ROOT_PREFIX))
    }
}

fn validate_path(path: &str, managed_only: bool) -> Result<(&str, &str), String> {
    let suffix = path
        .strip_prefix('\\')
        .ok_or("Use an absolute Task Scheduler path.")?;
    for name in suffix.split('\\') {
        validate_name(name)?;
    }
    if managed_only && !managed(path) {
        return Err("This operation only accepts WindowsAxon scheduled tasks.".into());
    }
    let separator = path.rfind('\\').unwrap();
    Ok((&path[..separator.max(1)], &path[separator + 1..]))
}

fn trigger(args: &CreateArgs, sid: &str) -> Result<String, String> {
    let schedule = args.schedule.as_str();
    if !matches!(schedule, "once" | "daily" | "weekly" | "logon") {
        return Err("schedule must be once, daily, weekly, or logon.".into());
    }
    let mut boundary = String::new();
    if schedule != "logon" || !args.start.is_empty() {
        let timezone = TimeZone::system();
        let invalid = "Use a valid local start time in yyyy-MM-ddTHH:mm format.";
        let local = if matches!(schedule, "daily" | "weekly")
            && matches!(args.start.len(), 5 | 8)
            && !args.start.contains('T')
        {
            let time = args.start.parse::<Time>().map_err(|_| invalid)?;
            Timestamp::now()
                .to_zoned(timezone.clone())
                .date()
                .to_datetime(time)
        } else {
            if !matches!(args.start.len(), 16 | 19) || args.start.as_bytes().get(10) != Some(&b'T')
            {
                return Err(invalid.into());
            }
            args.start.parse::<DateTime>().map_err(|_| invalid)?
        };
        if matches!(
            timezone.to_ambiguous_zoned(local).offset(),
            AmbiguousOffset::Gap { .. }
        ) {
            return Err("The start time falls in a daylight saving time gap.".into());
        }
        boundary = format!(
            "<StartBoundary>{}</StartBoundary>",
            local.strftime("%Y-%m-%dT%H:%M:%S")
        );
    }
    Ok(match schedule {
        "once" => format!("<TimeTrigger>{boundary}</TimeTrigger>"),
        "daily" => {
            let days = args.every_days;
            if !(1..=365).contains(&days) {
                return Err("Use a daily interval from 1 to 365.".into());
            }
            format!(
                "<CalendarTrigger>{boundary}<ScheduleByDay><DaysInterval>{days}</DaysInterval></ScheduleByDay></CalendarTrigger>"
            )
        }
        "weekly" => {
            const DAYS: [&str; 7] = [
                "Sunday",
                "Monday",
                "Tuesday",
                "Wednesday",
                "Thursday",
                "Friday",
                "Saturday",
            ];
            let days = args.days.as_deref().unwrap_or_default();
            if days.is_empty()
                || days
                    .iter()
                    .any(|day| !DAYS.iter().any(|value| day.eq_ignore_ascii_case(value)))
            {
                return Err("Provide at least one full English weekday name.".into());
            }
            let names: String = DAYS
                .iter()
                .filter(|day| days.iter().any(|value| value.eq_ignore_ascii_case(day)))
                .map(|day| format!("<{day}/>"))
                .collect();
            format!(
                "<CalendarTrigger>{boundary}<ScheduleByWeek><WeeksInterval>1</WeeksInterval><DaysOfWeek>{names}</DaysOfWeek></ScheduleByWeek></CalendarTrigger>"
            )
        }
        _ => format!(
            "<LogonTrigger>{boundary}<UserId>{}</UserId></LogonTrigger>",
            escape(sid)
        ),
    })
}

fn definition(
    args: &CreateArgs,
    sid: &str,
    scripts: &ScheduledScripts,
    data: &Path,
) -> Result<String, String> {
    let trigger = trigger(args, sid)?;
    let working = Path::new(&args.working_directory);
    if !args.working_directory.is_empty() && !working.is_absolute() {
        return Err("Use an absolute working directory.".into());
    }
    let working = if args.working_directory.is_empty() {
        Default::default()
    } else {
        absolute(working)?
    };
    let (program, arguments, working) = if args.script_id.is_empty() {
        let program = Path::new(&args.program);
        if !program.is_absolute() {
            return Err("Use an absolute program path.".into());
        }
        (absolute(program)?, args.arguments.clone(), working)
    } else {
        if !args.program.is_empty() {
            return Err("Supply exactly one of program or scriptId.".into());
        }
        if !args.arguments.is_empty() {
            return Err("Arguments are supported only with program.".into());
        }
        let (program, arguments, folder) = scripts.prepare(&args.script_id, &args.name, data)?;
        (
            program,
            arguments,
            if working.as_os_str().is_empty() {
                folder
            } else {
                working
            },
        )
    };
    let optional = |name, value: &str| {
        if value.is_empty() {
            String::new()
        } else {
            format!("<{name}>{}</{name}>", escape(value))
        }
    };
    let description = escape(&args.description);
    let sid = escape(sid);
    let program = program.to_string_lossy();
    let command = escape(program.as_ref());
    let arguments = optional("Arguments", &arguments);
    let working = optional("WorkingDirectory", &working.to_string_lossy());
    Ok(format!(
        r#"<Task xmlns="{NS}" version="1.2">
<RegistrationInfo><Description>{description}</Description><Source>WindowsAxon</Source></RegistrationInfo>
<Triggers>{trigger}</Triggers>
<Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries></Settings>
<Actions Context="Author"><Exec><Command>{command}</Command>{arguments}{working}</Exec></Actions>
</Task>"#
    ))
}

fn with_service<T>(run: impl FnOnce(&ITaskService) -> Result<T, String>) -> Result<T, String> {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let task_service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }.map_err(error)?;
    let empty = VARIANT::default();
    unsafe { task_service.Connect(&empty, &empty, &empty, &empty) }.map_err(error)?;
    run(&task_service)
}

fn is_missing(code: HRESULT) -> bool {
    code == ERROR_FILE_NOT_FOUND.to_hresult() || code == ERROR_PATH_NOT_FOUND.to_hresult()
}

fn optional<T>(result: windows::core::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(item) => Ok(Some(item)),
        Err(error) if is_missing(error.code()) => Ok(None),
        Err(failure) => Err(error(failure)),
    }
}

fn folder(service: &ITaskService, path: &str) -> Result<Option<ITaskFolder>, String> {
    optional(unsafe { service.GetFolder(&BSTR::from(path)) })
}

fn lookup(folder: &ITaskFolder, name: &str) -> Result<Option<IRegisteredTask>, String> {
    optional(unsafe { folder.GetTask(&BSTR::from(name)) })
}

fn locate(
    service: &ITaskService,
    path: &str,
    managed_only: bool,
) -> Result<(ITaskFolder, IRegisteredTask), String> {
    let (parent, name) = validate_path(path, managed_only)?;
    let missing = || format!("Scheduled task '{path}' was not found.");
    let folder = folder(service, parent)?.ok_or_else(missing)?;
    let task = lookup(&folder, name)?.ok_or_else(missing)?;
    Ok((folder, task))
}

fn status(task: &IRegisteredTask) -> Result<Status, String> {
    unsafe {
        Ok(Status {
            path: task.Path().map_err(error)?.to_string(),
            state: match task.State().map_err(error)?.0 {
                1 => "Disabled",
                2 => "Queued",
                3 => "Ready",
                4 => "Running",
                _ => "Unknown",
            },
            enabled: task.Enabled().map_err(error)? != VARIANT_FALSE,
            last_run_time: task_time(task.LastRunTime().map_err(error)?),
            last_task_result: task.LastTaskResult().map_err(error)?,
            next_run_time: task_time(task.NextRunTime().map_err(error)?),
        })
    }
}

fn task_time(value: f64) -> Option<String> {
    let mut local = SYSTEMTIME::default();
    if unsafe { VariantTimeToSystemTime(value, &mut local) } == 0 || local.wYear <= 1900 {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    ))
}

fn list(args: ListArgs) -> ToolResult {
    with_service(|service| {
        let root = folder(service, r"\")?.ok_or("Task Scheduler root folder was not found.")?;
        let mut pending = vec![(root, args.include_other_tasks)];
        if !args.include_other_tasks
            && let Some(managed) = folder(service, FOLDER)?
        {
            pending.push((managed, true));
        }
        let name = args.name.to_lowercase();
        let mut results = Vec::new();
        unsafe {
            while let Some((folder, recurse)) = pending.pop() {
                let tasks = match folder.GetTasks(TASK_ENUM_HIDDEN.0) {
                    Ok(tasks) => tasks,
                    Err(failure) if failure.code() == ERROR_ACCESS_DENIED.to_hresult() => continue,
                    Err(failure) => return Err(error(failure)),
                };
                for index in 1..=tasks.Count().map_err(error)? {
                    let variant = wmi::Variant::I4(index).try_into().map_err(error)?;
                    let task = tasks.get_Item(&variant).map_err(error)?;
                    if (args.include_other_tasks
                        || managed(&task.Path().map_err(error)?.to_string()))
                        && task
                            .Name()
                            .map_err(error)?
                            .to_string()
                            .to_lowercase()
                            .contains(&name)
                    {
                        results.push(status(&task)?);
                        if results.len() == 50 {
                            return json_result(results);
                        }
                    }
                }
                if recurse {
                    let children = folder.GetFolders(0).map_err(error)?;
                    for index in (1..=children.Count().map_err(error)?).rev() {
                        let variant = wmi::Variant::I4(index).try_into().map_err(error)?;
                        let child = children.get_Item(&variant).map_err(error)?;
                        if (args.include_other_tasks && args.include_microsoft)
                            || !child
                                .Path()
                                .map_err(error)?
                                .to_string()
                                .eq_ignore_ascii_case(r"\Microsoft")
                        {
                            pending.push((child, true));
                        }
                    }
                }
            }
        }
        json_result(results)
    })
}

fn get(args: GetArgs) -> ToolResult {
    with_service(|service| {
        let (_, task) = locate(service, &args.path, !args.include_other_tasks)?;
        let xml = task_xml(&task)?;
        let definition = roxmltree::Document::parse(&xml).map_err(error)?;
        let root = definition.root_element();
        let fragment = |name| {
            root.children()
                .find(|node| node.has_tag_name((NS, name)))
                .map(|node| &xml[node.range()])
        };
        json_result(
            json!({"Status": status(&task)?, "Triggers": fragment("Triggers"), "Actions": fragment("Actions"),
            "Principal": fragment("Principals"), "Xml": xml.chars().take(4000).collect::<String>()}),
        )
    })
}

fn create(args: CreateArgs, journal: &Journal, scripts: &ScheduledScripts) -> ToolResult {
    validate_name(&args.name)?;
    let sid = user_sid()?;
    journal.transaction(|writer| {
        with_service(|service| {
            let root = folder(service, r"\")?.ok_or("Task Scheduler root folder was not found.")?;
            let root_name = format!("{ROOT_PREFIX}{}", args.name);
            let managed = folder(service, FOLDER)?;
            if lookup(&root, &root_name)?.is_some()
                || managed
                    .as_ref()
                    .map(|folder| lookup(folder, &args.name))
                    .transpose()?
                    .flatten()
                    .is_some()
            {
                return Err(format!(
                    "A scheduled task named '{}' already exists.",
                    args.name
                ));
            }
            let xml = definition(&args, &sid, scripts, journal.data_folder()?)?;
            let destination = match managed {
                Some(folder) => Some(folder),
                None => match unsafe {
                    root.CreateFolder(&BSTR::from(&FOLDER[1..]), &VARIANT::default())
                } {
                    Ok(folder) => Some(folder),
                    Err(failure) if failure.code() == ERROR_ACCESS_DENIED.to_hresult() => None,
                    Err(failure) if failure.code() == ERROR_ALREADY_EXISTS.to_hresult() => {
                        folder(service, FOLDER)?
                    }
                    Err(failure) => return Err(error(failure)),
                },
            };
            let (location, name) = destination
                .as_ref()
                .map_or((&root, root_name.as_str()), |location| {
                    (location, args.name.as_str())
                });
            let task = register_task(location, name, &xml, &sid, TASK_CREATE.0)?;
            let path = unsafe { task.Path() }.map_err(error)?.to_string();
            writer.record(
                "scheduled_task",
                "task_create",
                &path,
                None,
                Some(task_xml(&task)?),
            )?;
            json_result(status(&task)?)
        })
    })
}

fn delete(args: PathArgs, journal: &Journal) -> ToolResult {
    let (_, name) = validate_path(&args.path, true)?;
    journal.transaction(|writer| {
        with_service(|service| {
            let (folder, task) = locate(service, &args.path, true)?;
            let xml = task_xml(&task)?;
            check_principal(&xml, &user_sid()?)?;
            let path = unsafe { task.Path() }.map_err(error)?.to_string();
            unsafe { folder.DeleteTask(&BSTR::from(name), 0) }.map_err(error)?;
            writer.record("scheduled_task", "task_delete", &path, Some(xml), None)?;
            Ok(format!("Deleted scheduled task {path}."))
        })
    })
}

fn set_enabled(args: EnableArgs, journal: &Journal) -> ToolResult {
    validate_path(&args.path, true)?;
    journal.transaction(|writer| {
        with_service(|service| {
            let (_, task) = locate(service, &args.path, true)?;
            let original = status(&task)?;
            if original.enabled == args.enabled {
                return json_result(original);
            }
            let xml = task_xml(&task)?;
            check_principal(&xml, &user_sid()?)?;
            unsafe {
                task.SetEnabled(if args.enabled {
                    VARIANT_TRUE
                } else {
                    VARIANT_FALSE
                })
            }
            .map_err(error)?;
            let (_, current) = locate(service, &args.path, true)?;
            let result = status(&current)?;
            writer.record(
                "scheduled_task",
                "task_set_enabled",
                &result.path,
                Some(xml),
                Some(task_xml(&current)?),
            )?;
            if result.enabled != args.enabled {
                return Err("The scheduled task's enabled state was not verified.".into());
            }
            json_result(result)
        })
    })
}

fn run(args: PathArgs) -> ToolResult {
    with_service(|service| {
        let (_, task) = locate(service, &args.path, true)?;
        check_principal(&task_xml(&task)?, &user_sid()?)?;
        let path = unsafe { task.Path() }.map_err(error)?;
        unsafe { task.Run(&VARIANT::default()) }.map_err(error)?;
        Ok(format!("Requested a run of scheduled task {path}."))
    })
}

pub(super) fn current(path: &str) -> Result<Option<String>, String> {
    let (parent, name) = validate_path(path, true)?;
    with_service(|service| {
        let Some(folder) = folder(service, parent)? else {
            return Ok(None);
        };
        lookup(&folder, name)?
            .map(|task| task_xml(&task))
            .transpose()
    })
}

pub(super) fn restore(path: &str, previous: Option<&str>) -> Result<(), String> {
    let (parent, name) = validate_path(path, true)?;
    with_service(|service| {
        let folder = folder(service, parent)?.ok_or("The scheduled task folder was not found.")?;
        let current = lookup(&folder, name)?;
        let sid = user_sid()?;
        if let Some(task) = &current {
            check_principal(&task_xml(task)?, &sid)?;
        }
        if let Some(previous) = previous {
            check_principal(previous, &sid)?;
            let flags = if current.is_some() {
                TASK_UPDATE.0
            } else {
                TASK_CREATE.0
            };
            register_task(
                &folder,
                name,
                previous,
                &sid,
                flags | TASK_IGNORE_REGISTRATION_TRIGGERS.0,
            )?;
        } else if current.is_some() {
            unsafe { folder.DeleteTask(&BSTR::from(name), 0) }.map_err(error)?;
        }
        Ok(())
    })
}

fn task_xml(task: &IRegisteredTask) -> ToolResult {
    unsafe { task.Xml() }
        .map(|value| value.to_string())
        .map_err(error)
}

fn check_principal(xml: &str, sid: &str) -> Result<(), String> {
    let document = roxmltree::Document::parse(xml).map_err(error)?;
    let Some(principals) = document
        .root_element()
        .children()
        .find(|node| node.has_tag_name((NS, "Principals")))
    else {
        return Err(privilege_error());
    };
    let mut principals = principals
        .children()
        .filter(|node| node.has_tag_name((NS, "Principal")));
    let Some(principal) = principals.next() else {
        return Err(privilege_error());
    };
    let field = |name| {
        principal
            .children()
            .find(|node| node.has_tag_name((NS, name)))
            .and_then(|node| node.text())
    };
    if principals.next().is_some()
        || field("UserId") != Some(sid)
        || field("LogonType") != Some("InteractiveToken")
        || !matches!(field("RunLevel"), None | Some("LeastPrivilege"))
    {
        return Err(privilege_error());
    }
    Ok(())
}

fn privilege_error() -> String {
    "This operation requires a task that runs with the current user's limited privileges.".into()
}

fn register_task(
    folder: &ITaskFolder,
    name: &str,
    xml: &str,
    sid: &str,
    flags: i32,
) -> Result<IRegisteredTask, String> {
    let empty = VARIANT::default();
    let mut principal = wmi::Variant::String(sid.to_owned())
        .try_into()
        .map_err(error)?;
    unsafe {
        let result = folder.RegisterTask(
            &BSTR::from(name),
            &BSTR::from(xml),
            flags,
            &principal,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        );
        let _ = VariantClear(&mut principal);
        result.map_err(error)
    }
}

fn user_sid() -> ToolResult {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(error)?;
        let result = (|| {
            let mut size = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
            if size < size_of::<TOKEN_USER>() as u32 {
                return Err(error(windows::core::Error::from_thread()));
            }
            let mut bytes = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
            GetTokenInformation(
                token,
                TokenUser,
                Some(bytes.as_mut_ptr().cast()),
                size,
                &mut size,
            )
            .map_err(error)?;
            let info = &*bytes.as_ptr().cast::<TOKEN_USER>();
            let mut name = PWSTR::null();
            ConvertSidToStringSidW(info.User.Sid, &mut name).map_err(error)?;
            let result = name.to_string().map_err(error);
            let _ = LocalFree(Some(HLOCAL(name.0.cast())));
            result
        })();
        let _ = CloseHandle(token);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolSettings, tests::invoke};
    use uuid::Uuid;

    pub(super) static TASK_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub(super) struct Fixture {
        pub(super) name: String,
        folder_existed: bool,
    }

    impl Fixture {
        pub(super) fn new() -> Self {
            let folder_existed =
                with_service(|service| folder(service, FOLDER).map(|value| value.is_some()))
                    .unwrap();
            Self {
                name: format!("AxonRustTest-{}", Uuid::new_v4().simple()),
                folder_existed,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = with_service(|service| {
                let Some(root) = folder(service, r"\")? else {
                    return Ok(());
                };
                let prefix = format!("{ROOT_PREFIX}{}", self.name);
                if lookup(&root, &prefix)?.is_some() {
                    unsafe { root.DeleteTask(&BSTR::from(prefix), 0) }.map_err(error)?;
                }
                if let Some(managed) = folder(service, FOLDER)? {
                    if lookup(&managed, &self.name)?.is_some() {
                        unsafe { managed.DeleteTask(&BSTR::from(&self.name), 0) }.map_err(error)?;
                    }
                    if !self.folder_existed
                        && unsafe {
                            managed
                                .GetTasks(TASK_ENUM_HIDDEN.0)
                                .and_then(|tasks| tasks.Count())
                                .map_err(error)?
                                == 0
                                && managed
                                    .GetFolders(0)
                                    .and_then(|folders| folders.Count())
                                    .map_err(error)?
                                    == 0
                        }
                    {
                        let _ = unsafe { root.DeleteFolder(&BSTR::from(&FOLDER[1..]), 0) };
                    }
                }
                Ok(())
            });
        }
    }

    #[tokio::test]
    async fn scheduled_task_lifecycle_and_undo_use_real_task_scheduler() {
        let _guard = TASK_TESTS.lock().await;
        let fixture = Fixture::new();
        let data = tempfile::tempdir().unwrap();
        let set = ToolSet::new(ToolSettings {
            data_folder: Some(data.path().into()),
            ..ToolSettings::default()
        });
        let program = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\cmd.exe");
        let start = (Timestamp::now() + jiff::SignedDuration::from_hours(2))
            .to_zoned(TimeZone::system())
            .strftime("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let create_args = json!({"name": fixture.name, "schedule":"once", "start":start, "program":program,
            "arguments":"/d /c exit 0", "description":"Temporary scheduler test"});
        let created = invoke(&set, "task_create", create_args.clone())
            .await
            .unwrap();
        let created: Value = serde_json::from_str(&created).unwrap();
        let path = created["Path"].as_str().unwrap();
        assert!(managed(path));
        assert_eq!(created["State"], "Ready");
        assert!(
            invoke(&set, "task_create", create_args)
                .await
                .unwrap_err()
                .contains("already exists")
        );
        let list = invoke(&set, "task_list", json!({"name":fixture.name}))
            .await
            .unwrap();
        let list: Value = serde_json::from_str(&list).unwrap();
        assert_eq!(list[0]["Path"], path);
        let info = invoke(&set, "task_get", json!({"path":path}))
            .await
            .unwrap();
        let info: Value = serde_json::from_str(&info).unwrap();
        assert!(info["Triggers"].as_str().unwrap().contains(&start));
        assert!(info["Actions"].as_str().unwrap().contains("/d /c exit 0"));
        assert!(
            info["Principal"]
                .as_str()
                .unwrap()
                .contains(&user_sid().unwrap())
        );

        let disabled = invoke(
            &set,
            "task_set_enabled",
            json!({"path":path,"enabled":false}),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&disabled).unwrap()["Enabled"],
            false
        );
        let undone = invoke(&set, "undo_last", json!({})).await.unwrap();
        assert!(
            undone.starts_with(&format!("Restored {path} to ")),
            "{undone}"
        );
        let info = invoke(&set, "task_get", json!({"path":path}))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&info).unwrap()["Status"]["Enabled"],
            true
        );
        assert_eq!(
            invoke(&set, "task_run", json!({"path":path}))
                .await
                .unwrap(),
            format!("Requested a run of scheduled task {path}.")
        );
        let history = invoke(&set, "task_history", json!({"path":path}))
            .await
            .unwrap();
        let history: Value = serde_json::from_str(&history).unwrap();
        assert_eq!(history["Path"], path);
        assert!(history["Events"].is_array());
        assert_eq!(
            invoke(&set, "task_delete", json!({"path":path}))
                .await
                .unwrap(),
            format!("Deleted scheduled task {path}.")
        );
        assert!(
            invoke(&set, "task_get", json!({"path":path}))
                .await
                .is_err()
        );
        let undone = invoke(&set, "undo_last", json!({})).await.unwrap();
        assert!(
            undone.starts_with(&format!("Restored {path} to ")),
            "{undone}"
        );
        assert!(invoke(&set, "task_get", json!({"path":path})).await.is_ok());
        let log = invoke(&set, "undo_list", json!({})).await.unwrap();
        for tool in [
            "task_create",
            "task_set_enabled",
            "task_delete",
            "undo_last",
        ] {
            assert!(log.contains(&format!("{tool} {path}:")));
        }
    }

    #[test]
    fn triggers_preserve_local_schedule_and_reject_invalid_paths() {
        let sid = "S-1-5-21-1";
        let mut args: CreateArgs = serde_json::from_value(json!({
            "name":"Report", "schedule":"daily", "start":"2030-06-04T15:30", "everyDays":2,
            "program":r"C:\Windows\System32\cmd.exe", "arguments":"/d /c exit 0", "description":"<test> & notes",
        })).unwrap();
        let data = tempfile::tempdir().unwrap();
        let xml = definition(&args, sid, &ScheduledScripts::default(), data.path()).unwrap();
        assert!(xml.contains("<StartBoundary>2030-06-04T15:30:00</StartBoundary>"));
        assert!(xml.contains("<DaysInterval>2</DaysInterval>"));
        assert!(xml.contains("&lt;test&gt; &amp; notes"));
        check_principal(&xml, sid).unwrap();
        assert!(check_principal(&xml.replace("LeastPrivilege", "HighestAvailable"), sid).is_err());
        args.schedule = "weekly".into();
        args.days = Some(vec!["monday".into(), "Thursday".into(), "Monday".into()]);
        assert!(
            trigger(&args, sid)
                .unwrap()
                .contains("<DaysOfWeek><Monday/><Thursday/></DaysOfWeek>")
        );
        args.schedule = "logon".into();
        args.start.clear();
        assert_eq!(
            trigger(&args, sid).unwrap(),
            "<LogonTrigger><UserId>S-1-5-21-1</UserId></LogonTrigger>"
        );
        assert!(validate_path(r"\Microsoft\other", true).is_err());
        assert!(validate_path(r"\WindowsAxon\..\Microsoft", true).is_err());
        assert!(validate_path(r#"\WindowsAxon\bad"name"#, true).is_err());
    }
}
