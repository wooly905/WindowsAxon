use crate::chat::Chat;
use octopus_core::updates::{ReleaseInfo, Updater, Version};
use std::{io::Write, sync::Arc};
use tauri::{AppHandle, State};
use tokio::sync::Mutex;

#[derive(Default)]
pub struct Updates(Mutex<Option<Arc<ReleaseInfo>>>);

fn display(version: Version) -> String {
    let Version(major, minor, patch) = version;
    format!("{major}.{minor}.{patch}")
}

#[tauri::command]
pub async fn check_update(
    app: AppHandle,
    chat: State<'_, Chat>,
    updates: State<'_, Updates>,
    automatic: bool,
) -> Result<Option<String>, String> {
    if automatic && cfg!(debug_assertions) {
        return Ok(None);
    }
    let version = Version::parse(&app.package_info().version.to_string())
        .ok_or("Invalid running version.")?;
    let updater = Updater::new().map_err(|error| error.to_string())?;
    let skipped = if automatic {
        std::fs::read_to_string(chat.profile.folder.join("skipped-rust-update")).ok()
    } else {
        None
    };
    let available = updater
        .latest_app()
        .await
        .filter(|release| release.should_prompt(version, skipped.as_deref()));
    let version = available.as_ref().map(|release| display(release.version));
    *updates.0.lock().await = available.map(Arc::new);
    Ok(version)
}

#[tauri::command]
pub async fn skip_update(chat: State<'_, Chat>, updates: State<'_, Updates>) -> Result<(), String> {
    let release = updates.0.lock().await.take().ok_or("No update to skip.")?;
    let folder = &chat.profile.folder;
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(|error| error.to_string())?;
    temp.write_all(display(release.version).as_bytes())
        .map_err(|error| error.to_string())?;
    temp.persist(folder.join("skipped-rust-update"))
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    chat: State<'_, Chat>,
    updates: State<'_, Updates>,
) -> Result<(), String> {
    let mut offer = updates.0.lock().await;
    let release = offer.as_ref().ok_or("Check for a Rust update first.")?;
    let updater = Updater::new().map_err(|error| error.to_string())?;
    let file = updater
        .download(
            release,
            &chat
                .profile
                .folder
                .join("updates")
                .join(display(release.version)),
        )
        .await
        .map_err(|error| error.to_string())?;
    std::process::Command::new(&file)
        .spawn()
        .map_err(|error| error.to_string())?;
    *offer = None;
    app.exit(0);
    Ok(())
}
