use super::validate_path;
use crate::{READ, ToolResult, ToolSet, error, json_result};
use jiff::{Timestamp, tz::TimeZone};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::mem::size_of;
use windows::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS},
        System::EventLog::{
            EVT_HANDLE, EVT_VARIANT, EvtChannelConfigEnabled, EvtClose,
            EvtGetChannelConfigProperty, EvtNext, EvtOpenChannelConfig, EvtQuery,
            EvtQueryChannelPath, EvtQueryReverseDirection, EvtRender, EvtRenderEventXml,
            EvtVarTypeBoolean,
        },
    },
    core::{HSTRING, w},
};

const CHANNEL: windows::core::PCWSTR = w!("Microsoft-Windows-TaskScheduler/Operational");
const EVENT_IDS: &str = "EventID=100 or EventID=101 or EventID=102 or EventID=103 or EventID=111 or EventID=128 or EventID=153 or EventID=201 or EventID=202 or EventID=203 or EventID=326 or EventID=327 or EventID=328 or EventID=329 or EventID=332 or EventID=333 or EventID=334";

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct HistoryArgs {
    path: String,
    #[serde(default = "twenty")]
    max_events: usize,
    #[serde(default)]
    include_other_tasks: bool,
}

fn twenty() -> usize {
    20
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct History {
    path: String,
    events: Vec<Event>,
    warning: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Event {
    event_id: u32,
    time: String,
    instance_id: Option<String>,
    status: &'static str,
    code: Option<u32>,
    detail: Option<&'static str>,
}

struct Handle(EVT_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { EvtClose(self.0) };
    }
}

pub(super) fn register(set: &mut ToolSet) {
    set.sync(
        "task_history",
        "Read execution events for one scheduled task by its full path.",
        READ,
        read,
    );
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskAlerts {
    pub bookmark: u64,
    pub messages: Vec<String>,
    pub warning: Option<&'static str>,
}

pub fn alerts(bookmark: u64) -> Result<TaskAlerts, String> {
    let warning = history_warning()?;
    let query = HSTRING::from(format!("*[System[({EVENT_IDS})]]"));
    let events = Handle(
        unsafe {
            EvtQuery(
                None,
                CHANNEL,
                &query,
                EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
            )
        }
        .map_err(error)?,
    );
    let mut latest = bookmark;
    let mut messages = Vec::new();
    let oldest = Timestamp::now() - jiff::SignedDuration::from_hours(24);
    for _ in 0..256 {
        let mut item = [0isize; 1];
        let mut returned = 0;
        match unsafe { EvtNext(events.0, &mut item, 3000, 0, &mut returned) } {
            Ok(()) if returned == 0 => break,
            Ok(()) => {}
            Err(error) if error.code() == ERROR_NO_MORE_ITEMS.to_hresult() => break,
            Err(failure) => return Err(error(failure)),
        }
        let xml = render(&Handle(EVT_HANDLE(item[0])))?;
        let document = roxmltree::Document::parse(&xml).map_err(error)?;
        let root = document.root_element();
        let Some(system) = child(root, "System") else {
            continue;
        };
        let Some(record) = child(system, "EventRecordID")
            .and_then(|id| id.text())
            .and_then(|id| id.parse::<u64>().ok())
        else {
            continue;
        };
        if record <= bookmark {
            break;
        }
        latest = latest.max(record);
        if child(system, "TimeCreated")
            .and_then(|node| node.attribute("SystemTime"))
            .and_then(|value| value.parse::<Timestamp>().ok())
            .is_some_and(|time| time < oldest)
        {
            break;
        }
        let path = child(root, "EventData")
            .and_then(|node| {
                node.children()
                    .find(|item| item.attribute("Name") == Some("TaskName"))
            })
            .and_then(|node| node.text())
            .filter(|path| super::managed(path));
        if let Some(path) = path
            && let Some(event) = parse_event(&xml, path)?
            && let Some(detail) = event.detail
        {
            messages.push(format!("{path}: {detail}"));
        }
    }
    Ok(TaskAlerts {
        bookmark: latest,
        messages,
        warning,
    })
}

fn history_warning() -> Result<Option<&'static str>, String> {
    unsafe {
        let config = Handle(EvtOpenChannelConfig(None, CHANNEL, 0).map_err(error)?);
        let mut property = EVT_VARIANT::default();
        let mut used = 0;
        EvtGetChannelConfigProperty(
            config.0,
            EvtChannelConfigEnabled,
            0,
            size_of::<EVT_VARIANT>() as u32,
            Some(&mut property),
            &mut used,
        )
        .map_err(error)?;
        if property.Type != EvtVarTypeBoolean.0 as u32 {
            return Err("Unexpected Task Scheduler history configuration.".into());
        }
        Ok((!property.Anonymous.BooleanVal.as_bool()).then_some(
            "Task Scheduler history is off. Only previously recorded events can be shown.",
        ))
    }
}

fn read(args: HistoryArgs) -> ToolResult {
    validate_path(&args.path, !args.include_other_tasks)?;
    if !(1..=50).contains(&args.max_events) {
        return Err("Use a limit from 1 to 50.".into());
    }
    let query = HSTRING::from(format!(
        r#"*[System[({EVENT_IDS})] and EventData[Data[@Name='TaskName']="{}"]]"#,
        args.path
    ));
    let warning = history_warning()?;
    unsafe {
        let events = Handle(
            EvtQuery(
                None,
                CHANNEL,
                &query,
                EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
            )
            .map_err(error)?,
        );
        let mut results = Vec::new();
        while results.len() < args.max_events {
            let mut record = [0isize; 1];
            let mut returned = 0;
            match EvtNext(events.0, &mut record, 3000, 0, &mut returned) {
                Ok(()) if returned == 0 => break,
                Ok(()) => {}
                Err(failure) if failure.code() == ERROR_NO_MORE_ITEMS.to_hresult() => break,
                Err(failure) => return Err(error(failure)),
            }
            let record = Handle(EVT_HANDLE(record[0]));
            if let Some(event) = parse_event(&render(&record)?, &args.path)? {
                results.push(event);
            }
        }
        json_result(History {
            path: args.path,
            events: results,
            warning,
        })
    }
}

fn render(record: &Handle) -> ToolResult {
    let (mut bytes, mut count) = (0, 0);
    unsafe {
        match EvtRender(
            None,
            record.0,
            EvtRenderEventXml.0,
            0,
            None,
            &mut bytes,
            &mut count,
        ) {
            Err(failure) if failure.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            Err(failure) => return Err(error(failure)),
            Ok(()) => return Ok(String::new()),
        }
        if bytes > 1024 * 1024 {
            return Err("Task Scheduler event exceeds the size limit.".into());
        }
        let mut data = vec![0u16; (bytes as usize).div_ceil(2)];
        EvtRender(
            None,
            record.0,
            EvtRenderEventXml.0,
            bytes,
            Some(data.as_mut_ptr().cast()),
            &mut bytes,
            &mut count,
        )
        .map_err(error)?;
        let length = data
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(data.len());
        String::from_utf16(&data[..length]).map_err(error)
    }
}

fn parse_event(xml: &str, path: &str) -> Result<Option<Event>, String> {
    let document = roxmltree::Document::parse(xml).map_err(error)?;
    let root = document.root_element();
    let Some(system) = child(root, "System") else {
        return Ok(None);
    };
    let Some(data) = child(root, "EventData") else {
        return Ok(None);
    };
    let field = |name| {
        data.children()
            .find(|item| item.has_tag_name("Data") && item.attribute("Name") == Some(name))
            .and_then(|item| item.text())
    };
    if !field("TaskName").is_some_and(|value| value.eq_ignore_ascii_case(path)) {
        return Ok(None);
    }
    let Some(id) = child(system, "EventID")
        .and_then(|node| node.text())
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return Ok(None);
    };
    let Some(time) = child(system, "TimeCreated")
        .and_then(|node| node.attribute("SystemTime"))
        .and_then(|value| value.parse::<Timestamp>().ok())
    else {
        return Ok(None);
    };
    let time = time
        .to_zoned(TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string();
    let instance_id = field("TaskInstanceId")
        .or_else(|| field("InstanceId"))
        .map(str::to_owned);
    let code = field("ResultCode").and_then(|value| value.parse::<u32>().ok());
    let action = field("ActionName").and_then(|path| std::path::Path::new(path).file_name());
    let detail = match id {
        101 | 103 => Some("Task Scheduler could not start the task."),
        128 => Some("The task passed its scheduled end time."),
        153 => Some("The task missed its scheduled time."),
        201 if matches!(code, Some(0x57A01 | 0x8007_7A01))
            && action.is_some_and(|name| name.eq_ignore_ascii_case("powershell.exe")) =>
        {
            Some("An administrator PowerShell policy blocked the script.")
        }
        201 if code.is_some_and(|code| code != 0) => Some("The program returned an error."),
        202 => Some("Task Scheduler could not complete the action."),
        203 => Some("Task Scheduler could not launch the action."),
        326 | 327 => Some("Battery conditions prevented the task from running."),
        328 => Some("The computer was no longer idle."),
        329 => Some("The task exceeded its time limit."),
        332 => Some("The task's user was not signed in."),
        333 | 334 => Some("The Windows session did not allow the task to run."),
        _ => None,
    };
    let status = if detail.is_some() {
        "Failed"
    } else {
        match id {
            100 => "Started",
            102 => "RunEnded",
            111 => "Stopped",
            201 if code == Some(0) => "ActionSucceeded",
            201 => "ActionCompleted",
            _ => return Ok(None),
        }
    };
    Ok(Some(Event {
        event_id: id,
        time,
        instance_id,
        status,
        code,
        detail,
    }))
}

fn child<'a, 'input>(
    root: roxmltree::Node<'a, 'input>,
    name: &str,
) -> Option<roxmltree::Node<'a, 'input>> {
    root.children().find(|node| node.has_tag_name(name))
}
