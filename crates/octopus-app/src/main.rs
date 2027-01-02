#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chat;
mod history;
mod hub_files;
mod mesh;
mod mesh_files;
mod mesh_jobs;
mod profile;
mod result_tools;
mod skills;
mod terminal;
mod updates;

use profile::Profile;
use tauri::{Manager, RunEvent, WebviewWindowBuilder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let profile = Profile::from_args()?;
    let webview = profile.folder.join("tauri-webview");
    std::fs::create_dir_all(&webview)?;
    let buffer = octopus_tools::TerminalBuffer::default();
    tauri::Builder::default()
        .manage(terminal::Terminal::new(buffer.clone()))
        .manage(updates::Updates::default())
        .setup(move |app| {
            let mesh = mesh::Mesh::start(
                profile
                    .load()
                    .and_then(|settings| mesh::Config::parse(&settings.models.chat.mesh)),
                profile.consensus_folder(),
                profile.folder.join("received"),
                mesh_jobs::Jobs::new(profile.clone()),
            );
            app.manage(chat::Chat::new(profile, mesh.subscribe(), buffer));
            app.manage(mesh);
            let window = &app.config().app.windows[0];
            WebviewWindowBuilder::from_config(app, window)?
                .data_directory(webview)
                .on_navigation(|url| {
                    matches!(
                        (url.scheme(), url.host_str(), url.port()),
                        ("tauri", Some("localhost"), None)
                            | ("http", Some("tauri.localhost"), None)
                    )
                })
                .build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            chat::send_message,
            chat::answer_approval,
            chat::stop_chat,
            chat::new_chat,
            chat::load_settings,
            chat::save_settings,
            history::chat_history,
            skills::skill_list,
            skills::skill_read,
            skills::skill_save,
            skills::skill_delete,
            scheduled_alerts,
            updates::check_update,
            updates::skip_update,
            updates::install_update,
            mesh::mesh_status,
            terminal::terminal_start,
            terminal::terminal_send,
            terminal::terminal_stop
        ])
        .build(tauri::generate_context!())?
        .run(|app, event| {
            if matches!(event, RunEvent::Exit) {
                let chat = app.state::<chat::Chat>();
                let mesh = app.state::<mesh::Mesh>();
                let terminal = app.state::<terminal::Terminal>();
                tauri::async_runtime::block_on(async {
                    tokio::join!(chat.shutdown(), mesh.shutdown(), terminal.shutdown());
                });
            }
        });
    Ok(())
}

#[tauri::command]
async fn scheduled_alerts(bookmark: u64) -> Result<octopus_tools::TaskAlerts, String> {
    tokio::task::spawn_blocking(move || octopus_tools::task_alerts(bookmark))
        .await
        .map_err(|error| error.to_string())?
}
