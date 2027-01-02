use super::*;
use crate::{ToolSettings, tests::invoke};
use serde_json::{Value, json};
use std::cell::RefCell;

#[test]
fn settings_journal_records_readback_after_success_and_partial_failure() {
    let root = tempfile::tempdir().unwrap();
    let journal = Journal::new(Some(root.path().into()));
    let value = RefCell::new(Some("50".to_owned()));
    let change = |level: &str, fails: bool| {
        change_setting(
            &journal,
            "brightness_set",
            "brightness",
            |_| Ok(level.to_owned()),
            || Ok(value.borrow().clone()),
            |new| {
                value.replace(new.map(str::to_owned));
                if fails {
                    Err("fixture returned an error after its write".into())
                } else {
                    Ok(())
                }
            },
        )
    };
    assert_eq!(
        change("60", false).unwrap(),
        "Setting updated and read back: 60. Undo is available."
    );
    assert_eq!(
        change("70", true).unwrap_err(),
        "fixture returned an error after its write"
    );
    let journal = std::fs::read_to_string(root.path().join("undo/journal.jsonl")).unwrap();
    let records: Vec<Value> = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["PreviousValue"], "50");
    assert_eq!(records[0]["NewValue"], "60");
    assert_eq!(records[1]["PreviousValue"], "60");
    assert_eq!(records[1]["NewValue"], "70");
}

#[tokio::test]
async fn settings_tools_validate_input_and_verify_the_active_power_plan() {
    let root = tempfile::tempdir().unwrap();
    let set = ToolSet::new(ToolSettings {
        data_folder: Some(root.path().into()),
        ..ToolSettings::default()
    });
    for (tool, args, detail) in [
        (
            "wallpaper_set",
            json!({"path":root.path().join("missing.jpg")}),
            "Choose an existing image file.",
        ),
        (
            "theme_set_mode",
            json!({"mode":"invalid"}),
            "Invalid mode or target.",
        ),
        (
            "theme_apply",
            json!({"path":root.path().join("missing.theme")}),
            "Use a path from theme_list.",
        ),
        ("volume_set", json!({"level":101}), "Volume must be 0-100."),
        (
            "brightness_set",
            json!({"level":101}),
            "Brightness must be 0-100.",
        ),
        (
            "printer_set_default",
            json!({"name":Uuid::new_v4().to_string()}),
            "Printer is not installed.",
        ),
    ] {
        assert_eq!(invoke(&set, tool, args).await.unwrap_err(), detail);
    }
    assert!(
        invoke(&set, "power_plan_set", json!({"id":"invalid"}))
            .await
            .is_err()
    );
    assert_eq!(
        invoke(&set, "undo_list", json!({})).await.unwrap(),
        "WindowsAxon made no changes in the last 7 days."
    );
    let active = current("power-plan").unwrap().unwrap();
    assert_eq!(
        invoke(&set, "power_plan_set", json!({"id":active}))
            .await
            .unwrap(),
        format!("Setting updated and read back: {active}. Undo is available.")
    );
    assert_eq!(
        invoke(&set, "undo_last", json!({})).await.unwrap(),
        format!("Restored power-plan to {active}.")
    );
    assert_eq!(
        current("power-plan").unwrap().as_deref(),
        Some(active.as_str())
    );
}
