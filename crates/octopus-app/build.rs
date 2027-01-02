fn main() {
    let manifest = tauri_build::AppManifest::new().commands(&[
        "send_message",
        "answer_approval",
        "stop_chat",
        "new_chat",
        "load_settings",
        "save_settings",
        "chat_history",
        "skill_list",
        "skill_read",
        "skill_save",
        "skill_delete",
        "scheduled_alerts",
        "check_update",
        "skip_update",
        "install_update",
        "mesh_status",
        "terminal_start",
        "terminal_send",
        "terminal_stop",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("failed to build the Tauri application");
}
