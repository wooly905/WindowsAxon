use super::{
    execution::{checked, system_program},
    schedule::powershell_program,
};
use crate::{CHANGE, NoArgs, READ, ToolResult, ToolSet, error, json_result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{process::Command, sync::Mutex};
use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, PCWSTR},
};

const SETTINGS: &[&str] = &[
    "display",
    "sound",
    "network-wifi",
    "network-ethernet",
    "network-status",
    "bluetooth",
    "printers",
    "windowsupdate",
    "appsfeatures",
    "startupapps",
    "personalization",
    "personalization-background",
    "personalization-colors",
    "powersleep",
    "battery",
    "about",
    "storage",
];
const CONTROL: &[&str] = &[
    "Microsoft.ProgramsAndFeatures",
    "Microsoft.NetworkAndSharingCenter",
    "Microsoft.DevicesAndPrinters",
    "Microsoft.PowerOptions",
    "Microsoft.CredentialManager",
    "Microsoft.Sound",
    "Microsoft.System",
    "Microsoft.Mouse",
    "Microsoft.Keyboard",
];
const ADMIN: &[&str] = &[
    "devmgmt.msc",
    "eventvwr.msc",
    "services.msc",
    "taskschd.msc",
    "compmgmt.msc",
    "diskmgmt.msc",
    "printmanagement.msc",
    "perfmon.exe",
    "resmon.exe",
    "msinfo32.exe",
];

#[derive(Deserialize, JsonSchema)]
struct Page {
    page: String,
}
#[derive(Deserialize, JsonSchema)]
struct Name {
    #[serde(default)]
    name: String,
}
#[derive(Deserialize, JsonSchema)]
struct Id {
    id: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct App {
    id: String,
    name: String,
}

type Index = Arc<Mutex<Option<Vec<App>>>>;

pub(super) fn register(set: &mut ToolSet) {
    set.sync(
        "settings_open",
        "Open an allowlisted Windows Settings page.",
        CHANGE,
        |args: Page| {
            if !SETTINGS.contains(&args.page.as_str()) {
                return Err("Unsupported Settings page.".into());
            }
            shell(&format!("ms-settings:{}", args.page), None)
        },
    );
    set.sync(
        "control_panel_open",
        "Open an allowlisted canonical Control Panel item.",
        CHANGE,
        |args: Name| {
            if !CONTROL.contains(&args.name.as_str()) {
                return Err("Unsupported Control Panel item.".into());
            }
            let file = system_program("control.exe")?;
            shell(
                &file.to_string_lossy(),
                Some(&format!("/name {}", args.name)),
            )
        },
    );
    set.sync(
        "admin_tool_open",
        "Launch an allowlisted Windows management console. Windows controls any UAC prompt.",
        CHANGE,
        |args: Name| {
            if !ADMIN.contains(&args.name.as_str()) {
                return Err("Unsupported management console.".into());
            }
            let path = system_program(&args.name)?;
            if args.name.ends_with(".msc") {
                let mmc = system_program("mmc.exe")?;
                shell(
                    &mmc.to_string_lossy(),
                    Some(&format!("\"{}\"", path.display())),
                )
            } else {
                shell(&path.to_string_lossy(), None)
            }
        },
    );
    let index: Index = Arc::default();
    let search = index.clone();
    set.add(
        "app_find",
        "Find up to five installed Start menu apps by name. Returns stable app IDs.",
        READ,
        move |args: Name| {
            let index = search.clone();
            async move { select(&index, &args.name, true).await }
        },
    );
    let list = index.clone();
    set.add(
        "app_list",
        "List up to 50 indexed Start menu apps.",
        READ,
        move |args: Name| {
            let index = list.clone();
            async move { select(&index, &args.name, false).await }
        },
    );
    let refresh = index.clone();
    set.add(
        "app_refresh_index",
        "Refresh the Start menu app index.",
        READ,
        move |_: NoArgs| {
            let index = refresh.clone();
            async move {
                let mut saved = index.lock().await;
                let apps = read().await?;
                let count = apps.len();
                *saved = Some(apps);
                Ok(format!("Indexed {count} installed applications."))
            }
        },
    );
    set.add(
        "app_launch",
        "Request launch of an indexed app ID without command-line arguments.",
        CHANGE,
        move |args: Id| {
            let index = index.clone();
            async move {
                let saved = apps(&index).await?;
                let app = saved
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|app| app.id == args.id)
                    .ok_or("Use an app ID from app_find.")?;
                let launch = format!(r"shell:AppsFolder\{}", app.id);
                drop(saved);
                tokio::task::spawn_blocking(move || shell(&launch, None))
                    .await
                    .map_err(error)?
            }
        },
    );
}

async fn apps(index: &Index) -> Result<tokio::sync::MutexGuard<'_, Option<Vec<App>>>, String> {
    let mut index = index.lock().await;
    if index.is_none() {
        *index = Some(read().await?);
    }
    Ok(index)
}

async fn read() -> Result<Vec<App>, String> {
    let mut command = Command::new(powershell_program()?);
    command.args(["-NoProfile", "-NonInteractive", "-Command",
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new(); $ErrorActionPreference='Stop'; ConvertTo-Json -Compress -InputObject @(Get-StartApps | Select-Object Name,@{N='Id';E={$_.AppID}})"]);
    let text = checked(command, Duration::from_secs(60)).await?;
    let mut apps: Vec<App> =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(error)?;
    apps.retain(|app| !app.id.is_empty() && !app.id.contains(['\0', '\r', '\n', '"', '/', '\\']));
    apps.sort_by_cached_key(|app| app.name.to_lowercase());
    Ok(apps)
}

async fn select(index: &Index, query: &str, find: bool) -> ToolResult {
    let query = query.trim().to_lowercase();
    if find && query.is_empty() {
        return Err("Enter an application name.".into());
    }
    let saved = apps(index).await?;
    let mut found: Vec<_> = saved
        .as_ref()
        .unwrap()
        .iter()
        .filter(|app| {
            let name = app.name.to_lowercase();
            if find {
                query.split_whitespace().all(|token| name.contains(token))
            } else {
                name.contains(&query)
            }
        })
        .collect();
    if find {
        found.sort_by_key(|app| !app.name.eq_ignore_ascii_case(&query));
    }
    found.truncate(if find { 5 } else { 50 });
    json_result(found)
}

fn shell(target: &str, arguments: Option<&str>) -> ToolResult {
    let target = HSTRING::from(target);
    let arguments = arguments.map(HSTRING::from);
    let result = unsafe {
        ShellExecuteW(
            None,
            None,
            &target,
            arguments
                .as_ref()
                .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr())),
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(format!(
            "ShellExecuteW failed with code {}.",
            result.0 as isize
        ));
    }
    Ok("Windows accepted the launch request.".into())
}
