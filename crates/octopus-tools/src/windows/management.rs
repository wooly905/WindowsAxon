use super::{
    desktop::protected,
    execution::{checked, ps_script},
};
use crate::{CHANGE, DANGER, NoArgs, READ, ToolResult, ToolSet, error};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::{path::Path, time::Duration};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        },
    },
    core::PWSTR,
};

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Stop {
    process_id: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Events {
    log_name: Option<String>,
    level: Option<u8>,
    source: Option<String>,
    after: Option<String>,
    before: Option<String>,
    event_ids: Option<Vec<u32>>,
    max_events: Option<u8>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Printer {
    printer: String,
    job_id: Option<u32>,
}

pub(super) fn register(set: &mut ToolSet) {
    set.sync(
        "process_stop",
        "Stop a process owned by the current user. Protected processes are blocked.",
        DANGER,
        stop,
    );
    set.add("eventlog_list_logs", "List Windows event log names and available record counts.", READ,
        |_: NoArgs| async {
            checked(ps_script(r"
                $ErrorActionPreference = 'SilentlyContinue'
                $session = [Diagnostics.Eventing.Reader.EventLogSession]::GlobalSession
                $rows = foreach ($name in $session.GetLogNames()) {
                    $count = $null
                    try { $count = $session.GetLogInformation($name, 'LogName').RecordCount } catch {}
                    [pscustomobject]@{ Name=$name; RecordCount=$count }
                }
                ConvertTo-Json -Compress -InputObject @($rows)
            ", json!({}))?, Duration::from_secs(25)).await
        });
    set.add("eventlog_query", "Read the newest Windows events with optional numeric level, provider, event ID and time filters.", READ, events);
    set.add(
        "print_job_cancel",
        "Cancel current-user print jobs on an installed printer.",
        CHANGE,
        |args: Printer| async move {
            printer_name(&args.printer)?;
            checked(
                ps_script(
                    r"
                $queue = Get-PrintJob -PrinterName $p.printer
                $name = [Security.Principal.WindowsIdentity]::GetCurrent().Name
                $jobs = @($queue | Where-Object { ($null -eq $p.jobId -or $_.ID -eq $p.jobId) })
                foreach ($job in $jobs) {
                    if ($job.UserName -ine $name -and $job.UserName -ine $name.Split('\')[-1]) {
                        throw 'Only current-user print jobs may be cancelled.'
                    }
                }
                foreach ($job in $jobs) { Remove-PrintJob -InputObject $job }
                'Cancelled ' + $jobs.Count + ' jobs.'
            ",
                    json!({"printer": args.printer, "jobId": args.job_id}),
                )?,
                Duration::from_secs(30),
            )
            .await
        },
    );
    set.add("printer_print_test_page", "Ask an installed printer to print one Windows test page.", CHANGE,
        |args: Printer| async move {
            printer_name(&args.printer)?;
            checked(ps_script(r"
                $printer = Get-CimInstance Win32_Printer | Where-Object { $_.Name -ieq $p.printer } | Select-Object -First 1
                if ($null -eq $printer) { throw 'Printer not found.' }
                $result = Invoke-CimMethod -InputObject $printer -MethodName PrintTestPage
                if ($result.ReturnValue -ne 0) { throw ('Test page failed with code ' + $result.ReturnValue) }
                'Test page submitted.'
            ", json!({"printer": args.printer}))?, Duration::from_secs(30)).await
        });
}

fn printer_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.contains(['*', '?', '[', ']']) {
        return Err("Enter the exact printer name from printer_list.".into());
    }
    Ok(())
}

async fn events(args: Events) -> ToolResult {
    let level = args.level;
    let count = args.max_events.unwrap_or(20);
    if !(1..=50).contains(&count) {
        return Err("maxEvents must be 1 through 50.".into());
    }
    if level.is_some_and(|level| !(1..=5).contains(&level)) {
        return Err("level must be 1 through 5.".into());
    }
    if args.event_ids.as_ref().is_some_and(|ids| ids.len() > 64) {
        return Err("Use at most 64 event IDs.".into());
    }
    let date = |value: Option<String>| {
        value
            .map(|value| value.parse::<jiff::Timestamp>().map_err(error))
            .transpose()
    };
    let (after, before) = (date(args.after)?, date(args.before)?);
    if after
        .zip(before)
        .is_some_and(|(after, before)| after > before)
    {
        return Err("after must precede before.".into());
    }
    let log = args.log_name.as_deref().unwrap_or("Application");
    if log.trim().is_empty() || log.contains(['*', '?', '[', ']']) {
        return Err("Enter one exact log name.".into());
    }
    let output = checked(ps_script(r"
        $query = @{ LogName = $p.log }
        if ($null -ne $p.level) { $query.Level = [int]$p.level }
        if ($p.source) { $query.ProviderName = [System.Management.Automation.WildcardPattern]::Escape($p.source) }
        if ($p.after) { $query.StartTime = ([DateTimeOffset]::Parse($p.after)).LocalDateTime }
        if ($p.before) { $query.EndTime = ([DateTimeOffset]::Parse($p.before)).LocalDateTime }
        if ($p.ids -and $p.ids.Count -gt 0) { $query.Id = [int[]]$p.ids }
        $entries = @()
        try { $entries = Get-WinEvent -FilterHashtable $query -MaxEvents $p.count }
        catch { if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound,*') { throw } }
        $rows = foreach ($item in $entries) {
            $message = $null
            try { $message = $item.Message; if ($message -and $message.Length -gt 4096) { $message = $message.Substring(0,4096) } } catch {}
            [pscustomobject]@{ Id=$item.Id; Level=$item.Level; ProviderName=$item.ProviderName;
                TimeCreated=$item.TimeCreated.ToString('o'); Message=$message }
        }
        ConvertTo-Json -Compress -InputObject @($rows)
    ", json!({"log": log, "source": args.source, "level": level, "ids": args.event_ids,
        "after": after, "before": before, "count": count}))?, Duration::from_secs(30)).await?;
    Ok(output)
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn token_user(process: HANDLE) -> Result<Vec<usize>, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(error)?;
    let token = Handle(token);
    let mut size = 0;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut size) };
    if size == 0 {
        return Err("Could not read process owner.".into());
    }
    let mut data = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    }
    .map_err(error)?;
    Ok(data)
}

fn stop(args: Stop) -> ToolResult {
    if args.process_id == std::process::id() {
        return Err("WindowsAxon cannot stop itself.".into());
    }
    unsafe {
        let process = Handle(
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                args.process_id,
            )
            .map_err(error)?,
        );
        let mut path = vec![0u16; 32768];
        let mut size = path.len() as u32;
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut size,
        )
        .map_err(error)?;
        let path = String::from_utf16_lossy(&path[..size as usize]);
        let name = Path::new(&path)
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("Invalid process name.")?;
        if protected(name)
            || ["lsass", "lsaiso", "winlogon", "MsMpEng", "System", "csrss"]
                .iter()
                .any(|blocked| name.eq_ignore_ascii_case(blocked))
        {
            return Err("This process cannot be stopped.".into());
        }
        let owner = token_user(process.0)?;
        let current = token_user(GetCurrentProcess())?;
        let sid = |data: &[usize]| (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        EqualSid(sid(&owner), sid(&current))
            .map_err(|_| "Only current-user processes may be stopped.")?;
        TerminateProcess(process.0, 1).map_err(error)?;
        if WaitForSingleObject(process.0, 5000) != WAIT_OBJECT_0 {
            return Err("Process exit could not be verified.".into());
        }
    }
    Ok("Process exit verified.".into())
}
