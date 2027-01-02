use super::{
    elevated,
    execution::{checked, ps_script},
    undo::Journal,
};
use crate::{DANGER, NoArgs, READ, ToolResult, ToolSet, error};
use base64::{Engine, engine::general_purpose::STANDARD};
use octopus_core::approval::{ApprovalRule, Decision, ToolCall};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

const SEARCH: &str = r#"
    $searcher = (New-Object -ComObject Microsoft.Update.Session).CreateUpdateSearcher()
    $found = $searcher.Search("IsInstalled=0 and IsHidden=0").Updates
    $rows = foreach ($item in $found) {
        [pscustomobject]@{ Id=$item.Identity.UpdateID; Title=$item.Title;
            KB=@($item.KBArticleIDs); SizeMB=[math]::Round($item.MaxDownloadSize / 1MB, 1);
            Downloaded=$item.IsDownloaded; Mandatory=$item.IsMandatory; Severity=$item.MsrcSeverity;
            RebootMayBeRequired=$item.InstallationBehavior.RebootBehavior -ne 0 }
    }
    ConvertTo-Json -Depth 4 -Compress -InputObject @($rows)
"#;
const HISTORY: &str = r"
    $searcher = (New-Object -ComObject Microsoft.Update.Session).CreateUpdateSearcher()
    $codes = @('NotStarted','InProgress','Succeeded','SucceededWithErrors','Failed','Aborted')
    $count = [math]::Min($p.count, $searcher.GetTotalHistoryCount())
    $items = if ($count -gt 0) { $searcher.QueryHistory(0, $count) }
    $rows = foreach ($entry in $items) {
        if ($entry.Title) {
            [pscustomobject]@{ Date=$entry.Date.ToString('o'); Title=$entry.Title;
                Operation=if ($entry.Operation -eq 2) {'Uninstall'} else {'Install'};
                Result=$codes[[int]$entry.ResultCode]; HResult=('0x{0:X8}' -f $entry.HResult) }
        }
    }
    ConvertTo-Json -Compress -InputObject @($rows)
";

const INSTALL: &str = r#"
    $session = New-Object -ComObject Microsoft.Update.Session
    $session.ClientApplicationID = 'WindowsAxon'
    $codes = @('NotStarted','InProgress','Succeeded','SucceededWithErrors','Failed','Aborted')
    $found = $session.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0").Updates
    $pending = New-Object -ComObject Microsoft.Update.UpdateColl
    $ready = New-Object -ComObject Microsoft.Update.UpdateColl
    $rows = @{}
    foreach ($item in $found) {
        $id = $item.Identity.UpdateID
        if ($p.ids -notcontains $id) { continue }
        if (-not $item.EulaAccepted) { $item.AcceptEula() }
        $rows[$id] = [ordered]@{ Id=$id; Title=$item.Title; Download='NotStarted'; Install='NotStarted' }
        if ($item.IsDownloaded) { $rows[$id].Download='Succeeded'; [void]$ready.Add($item) }
        else { [void]$pending.Add($item) }
    }
    if ($pending.Count -gt 0) {
        $downloader = $session.CreateUpdateDownloader()
        $downloader.Updates = $pending
        $download = $downloader.Download()
        for ($i=0; $i -lt $pending.Count; $i++) {
            $item = $pending.Item($i)
            $rows[$item.Identity.UpdateID].Download=$codes[[int]$download.GetUpdateResult($i).ResultCode]
            if ($item.IsDownloaded) { [void]$ready.Add($item) }
        }
    }
    $reboot = $false
    if (-not $p.downloadOnly -and $ready.Count -gt 0) {
        $installer = $session.CreateUpdateInstaller()
        $installer.Updates = $ready
        $install = $installer.Install()
        for ($i=0; $i -lt $ready.Count; $i++) {
            $rows[$ready.Item($i).Identity.UpdateID].Install=$codes[[int]$install.GetUpdateResult($i).ResultCode]
        }
        $reboot = $install.RebootRequired
    }
    $missing = @($p.ids | Where-Object { -not $rows.ContainsKey($_) })
    ConvertTo-Json -Compress -Depth 5 -InputObject ([ordered]@{
        Updates=@($rows.Values); NotApplicable=$missing; RebootRequired=$reboot
    })
"#;

#[derive(Deserialize, JsonSchema)]
struct History {
    count: Option<u8>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Install {
    ids: Vec<String>,
    #[serde(default)]
    download_only: bool,
}

pub(crate) struct MaintenanceApproval;
impl ApprovalRule for MaintenanceApproval {
    fn applies_to(&self, name: &str) -> bool {
        matches!(name, "windows_update_install" | "winget_install")
    }
    fn requires_explicit_approval(&self, _: &ToolCall) -> bool {
        true
    }
    fn decide(&self, call: &ToolCall) -> Decision {
        let note = if call.name == "windows_update_install" {
            "Approve the selected Windows Update IDs. Windows requests administrator rights. This accepts update terms and does not restart Windows."
        } else {
            "Approve installation of this exact winget package from the winget source for the current user."
        };
        Decision {
            note: Some(note.into()),
            ..Decision::ASK
        }
    }
}

pub(super) fn register(set: &mut ToolSet, journal: Journal) {
    let last = Arc::new(Mutex::new(HashSet::new()));
    let search = last.clone();
    set.add(
        "windows_update_search",
        "Scan Windows Update for applicable, visible updates without installing anything.",
        READ,
        move |_: NoArgs| {
            let search = search.clone();
            async move {
                let output =
                    checked(ps_script(SEARCH, json!({}))?, Duration::from_secs(300)).await?;
                let rows: Vec<Value> = serde_json::from_str(&output).map_err(error)?;
                *search.lock().map_err(error)? = rows
                    .iter()
                    .filter_map(|row| Uuid::parse_str(row["Id"].as_str()?).ok())
                    .collect();
                Ok(output)
            }
        },
    );
    set.add(
        "windows_update_history",
        "Read the most recent 1–100 Windows Update history entries.",
        READ,
        |args: History| async move {
            let count = args.count.unwrap_or(20);
            if !(1..=100).contains(&count) {
                return Err("count must be 1–100.".into());
            }
            checked(
                ps_script(HISTORY, json!({"count": count}))?,
                Duration::from_secs(60),
            )
            .await
        },
    );
    set.add("windows_update_install", "Download or install selected IDs from the last Windows Update scan. Requests elevation and reports reboot requirements.", DANGER,
        move |args: Install| {
            let (journal, last) = (journal.clone(), last.clone());
            async move {
                let ids = {
                    let last = last.lock().map_err(error)?;
                    selected_ids(&last, args.ids)?
                };
                install(journal, ids, args.download_only).await
            }
        });
}

fn selected_ids(last: &HashSet<Uuid>, ids: Vec<String>) -> Result<Vec<String>, String> {
    if ids.is_empty() || ids.len() > 64 {
        return Err("Select 1–64 update IDs from the last scan.".into());
    }
    ids.into_iter()
        .map(|id| {
            let id = Uuid::parse_str(&id).map_err(|_| "Invalid Windows Update ID.")?;
            if !last.contains(&id) {
                return Err("An update ID was not in the last scan.".into());
            }
            Ok(id.hyphenated().to_string())
        })
        .collect()
}

async fn install(journal: Journal, ids: Vec<String>, download_only: bool) -> ToolResult {
    let folder = journal.data_folder()?.join("work").join(journal.session());
    tokio::fs::create_dir_all(&folder).await.map_err(error)?;
    let request = STANDARD.encode(json!({"ids": ids, "downloadOnly": download_only}).to_string());
    let input = format!(
        "$p=ConvertFrom-Json ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{request}')))\n{INSTALL}"
    );
    let temp = tempfile::Builder::new()
        .suffix(".ps1")
        .tempfile_in(folder)
        .map_err(error)?;
    tokio::fs::write(temp.path(), input.as_bytes())
        .await
        .map_err(error)?;
    let hash = format!("{:x}", Sha256::digest(input.as_bytes()));
    let response = elevated::launch(temp.path(), &hash, Duration::from_secs(3600)).await?;
    if response.exit_code != 0 {
        return Err(response.stderr);
    }
    let result: Value = serde_json::from_str(&response.stdout).map_err(error)?;
    Ok(result.to_string())
}
