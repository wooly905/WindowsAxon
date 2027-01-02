use super::{Apartment, NameArg};
use crate::{CHANGE, READ, SENSITIVE, ToolResult, ToolSet, error, json_result};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance},
            Ole::{SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound},
            Threading::{
                OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
                IUIAutomationTreeWalker, IUIAutomationValuePattern, UIA_PaneControlTypeId,
                UIA_TextControlTypeId, UIA_TextPatternId, UIA_ValuePatternId,
            },
            WindowsAndMessaging::{
                EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
                IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
            },
        },
    },
    core::{BOOL, PWSTR},
};
mod actions;
mod paint;

#[derive(Default)]
struct Desktop {
    windows: HashMap<String, Window>,
    references: HashMap<String, (String, Vec<i32>)>,
}

#[derive(Clone)]
struct Window {
    handle: isize,
    pid: u32,
    process: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct WindowArg {
    window_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ReadArg {
    window_id: String,
    reference: Option<String>,
}

pub(super) fn register(set: &mut ToolSet, skills: Option<PathBuf>) {
    let state = Arc::new(Mutex::new(Desktop::default()));
    let list_state = state.clone();
    set.sync(
        "ui_list_windows",
        "List visible windows and their IDs, optionally filtered by name.",
        READ,
        move |args: NameArg| list_state.lock().map_err(error)?.list(&args.name),
    );
    let snapshot_state = state.clone();
    set.sync(
        "ui_snapshot",
        "Read up to 50 visible controls of a listed window.",
        SENSITIVE,
        move |args: WindowArg| {
            snapshot_state
                .lock()
                .map_err(error)?
                .snapshot(&args.window_id)
        },
    );
    let focus_state = state.clone();
    set.sync(
        "ui_focus_window",
        "Focus a listed window and verify it is in the foreground.",
        CHANGE,
        move |args: WindowArg| focus_state.lock().map_err(error)?.focus(&args.window_id),
    );
    actions::register(set, state.clone());
    paint::register(set, state.clone(), skills);
    set.sync(
        "ui_read_text",
        "Read up to 1500 characters of a listed window or snapshot ref.",
        SENSITIVE,
        move |args: ReadArg| {
            state
                .lock()
                .map_err(error)?
                .read(&args.window_id, args.reference.as_deref())
        },
    );
}

fn process_name(pid: u32) -> Result<String, String> {
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(error)?;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        result.map_err(error)?;
    }
    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    Path::new(&path)
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or("Missing process name.".into())
}

pub(super) fn protected(name: &str) -> bool {
    [
        "WindowsAxon.App",
        "axon-app",
        "octopus-app",
        "CredentialUIBroker",
        "consent",
        "SecurityHealthHost",
        "SecHealthUI",
        "mstsc",
        "msrdc",
        "KeePass",
        "KeePassXC",
        "1Password",
        "Bitwarden",
        "LastPass",
    ]
    .iter()
    .any(|protected| name.eq_ignore_ascii_case(protected))
}

fn window_pid(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    pid
}

unsafe extern "system" fn collect_windows(window: HWND, data: LPARAM) -> BOOL {
    if unsafe { IsWindowVisible(window) }.as_bool() {
        let mut title = [0; 1024];
        let length = unsafe { GetWindowTextW(window, &mut title) } as usize;
        if length > 0 {
            let pid = window_pid(window);
            if pid != std::process::id()
                && let Ok(process) = process_name(pid)
            {
                let windows = unsafe { &mut *(data.0 as *mut Vec<(Window, String)>) };
                windows.push((
                    Window {
                        handle: window.0 as isize,
                        pid,
                        process,
                    },
                    String::from_utf16_lossy(&title[..length]),
                ));
            }
        }
    }
    true.into()
}

impl Desktop {
    fn list(&mut self, filter: &str) -> ToolResult {
        let mut found: Vec<(Window, String)> = Vec::new();
        unsafe {
            EnumWindows(
                Some(collect_windows),
                LPARAM((&mut found as *mut Vec<_>) as isize),
            )
        }
        .map_err(error)?;
        let filter = filter.trim().to_lowercase();
        self.windows.clear();
        self.references.clear();
        let rows: Vec<_> = found
            .into_iter()
            .filter(|(window, title)| {
                window.process.to_lowercase().contains(&filter)
                    || title.to_lowercase().contains(&filter)
            })
            .take(20)
            .map(|(window, title)| {
                let id = Uuid::new_v4().simple().to_string();
                let row = json!({"Id": id, "ProcessName": window.process, "Title": title});
                self.windows.insert(id, window);
                row
            })
            .collect();
        json_result(rows)
    }

    fn root(
        &self,
        window_id: &str,
        automation: &IUIAutomation,
    ) -> Result<(HWND, u32, IUIAutomationElement), String> {
        let window = self
            .windows
            .get(window_id)
            .ok_or("Use ui_list_windows to select an existing window.")?;
        let handle = HWND(window.handle as *mut _);
        let pid = window_pid(handle);
        if pid != window.pid
            || !unsafe { IsWindowVisible(handle) }.as_bool()
            || process_name(pid)? != window.process
        {
            return Err("Use ui_list_windows to select an existing window.".into());
        }
        if protected(&window.process) {
            return Err("Security, credential, password-manager, remote-desktop, and WindowsAxon windows cannot be controlled.".into());
        }
        let root = unsafe { automation.ElementFromHandle(handle) }.map_err(error)?;
        if unsafe { root.CurrentProcessId() }.map_err(error)? as u32 != pid {
            return Err("The window changed. Use ui_list_windows again.".into());
        }
        Ok((handle, pid, root))
    }

    fn snapshot(&mut self, window_id: &str) -> ToolResult {
        self.references.clear();
        let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
        let automation = automation()?;
        let (_, pid, root) = self.root(window_id, &automation)?;
        let walker = unsafe { automation.ControlViewWalker() }.map_err(error)?;
        let mut controls = Vec::new();
        walk(&walker, &root, pid, |element| {
            let control_type = unsafe { element.CurrentControlType() }.map_err(error)?;
            if control_type == UIA_PaneControlTypeId || control_type == UIA_TextControlTypeId {
                return Ok(false);
            }
            let id = Uuid::new_v4().simple().to_string()[..8].to_owned();
            controls.push(json!({
                "Ref": id,
                "Type": control_type_name(control_type.0),
                "Name": unsafe { element.CurrentName() }.map_err(error)?.to_string(),
                "AutomationId": unsafe { element.CurrentAutomationId() }.map_err(error)?.to_string(),
                "IsPassword": unsafe { element.CurrentIsPassword() }.map_err(error)?.as_bool()
            }));
            self.references
                .insert(id, (window_id.into(), runtime_id(element)?));
            Ok(controls.len() == 50)
        })?;
        json_result(
            json!({"Title": unsafe { root.CurrentName() }.map_err(error)?.to_string(), "Elements": controls}),
        )
    }

    fn focus(&self, window_id: &str) -> ToolResult {
        let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
        let automation = automation()?;
        let (handle, _, root) = self.root(window_id, &automation)?;
        unsafe {
            let _ = ShowWindow(handle, SW_RESTORE);
            let _ = SetForegroundWindow(handle);
            if GetForegroundWindow() != handle {
                root.SetFocus().map_err(error)?;
            }
            if GetForegroundWindow() != handle {
                return Err("Windows did not allow foreground focus.".into());
            }
        }
        Ok("Foreground window verified.".into())
    }

    fn read(&self, window_id: &str, reference: Option<&str>) -> ToolResult {
        let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
        let automation = automation()?;
        let (_, pid, root) = self.root(window_id, &automation)?;
        let target = if let Some(reference) = reference {
            self.find_ref(window_id, reference, &automation, pid, &root)?
        } else {
            root
        };
        read_text(&target)
    }

    fn find_ref(
        &self,
        window_id: &str,
        reference: &str,
        automation: &IUIAutomation,
        pid: u32,
        root: &IUIAutomationElement,
    ) -> Result<IUIAutomationElement, String> {
        let (_, id) = self
            .references
            .get(reference)
            .filter(|(source, _)| source == window_id)
            .ok_or("Take a new ui_snapshot; the ref is expired or unknown.")?;
        let walker = unsafe { automation.ControlViewWalker() }.map_err(error)?;
        let mut found = None;
        walk(&walker, root, pid, |element| {
            if runtime_id(element).is_ok_and(|candidate| candidate == *id) {
                found = Some(element.clone());
            }
            Ok(found.is_some())
        })?;
        found.ok_or_else(|| "The ref is no longer visible. Take a new ui_snapshot.".into())
    }
}

fn automation() -> Result<IUIAutomation, String> {
    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.map_err(error)
}

fn walk(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    pid: u32,
    mut visit: impl FnMut(&IUIAutomationElement) -> Result<bool, String>,
) -> Result<(), String> {
    let mut current = unsafe { walker.GetFirstChildElement(root) }.ok();
    let mut parents = Vec::new();
    for _ in 0..2000 {
        let Some(element) = current else {
            return Ok(());
        };
        if unsafe { element.CurrentProcessId() }.map_err(error)? as u32 == pid {
            if !unsafe { element.CurrentIsOffscreen() }
                .map_err(error)?
                .as_bool()
                && visit(&element)?
            {
                return Ok(());
            }
            if parents.len() < 64
                && let Ok(child) = unsafe { walker.GetFirstChildElement(&element) }
            {
                parents.push(element);
                current = Some(child);
                continue;
            }
        }
        current = unsafe { walker.GetNextSiblingElement(&element) }.ok();
        while current.is_none() {
            let Some(parent) = parents.pop() else {
                break;
            };
            current = unsafe { walker.GetNextSiblingElement(&parent) }.ok();
        }
    }
    Ok(())
}

fn runtime_id(element: &IUIAutomationElement) -> Result<Vec<i32>, String> {
    unsafe {
        let array = element.GetRuntimeId().map_err(error)?;
        if array.is_null() {
            return Err("Missing UI Automation runtime ID.".into());
        }
        let result = (|| {
            let first = SafeArrayGetLBound(array, 1).map_err(error)?;
            let last = SafeArrayGetUBound(array, 1).map_err(error)?;
            if last < first || i64::from(last) - i64::from(first) > 63 {
                return Err("Invalid UI Automation runtime ID.".into());
            }
            (first..=last)
                .map(|index| {
                    let mut value = 0i32;
                    SafeArrayGetElement(array, &index, (&mut value as *mut i32).cast())
                        .map_err(error)?;
                    Ok(value)
                })
                .collect()
        })();
        let _ = SafeArrayDestroy(array);
        result
    }
}

fn guard_element(element: &IUIAutomationElement) -> Result<(), String> {
    static SENSITIVE_CONTROL: OnceLock<regex::Regex> = OnceLock::new();
    let sensitive = SENSITIVE_CONTROL.get_or_init(|| regex::Regex::new(
        r"(?i)password|passcode|one.?time|verification.?code|security.?code|\botp\b|credit.?card|card.?number|\bcvv\b|\bcvc\b"
    ).unwrap());
    unsafe {
        let name = element.CurrentName().map_err(error)?.to_string();
        let id = element.CurrentAutomationId().map_err(error)?.to_string();
        if element.CurrentIsPassword().map_err(error)?.as_bool()
            || sensitive.is_match(&format!("{name} {id}"))
        {
            return Err(
                "Password, verification-code, and payment controls require the user.".into(),
            );
        }
    }
    Ok(())
}

fn read_text(element: &IUIAutomationElement) -> ToolResult {
    guard_element(element)?;
    unsafe {
        let text = if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        {
            pattern
                .DocumentRange()
                .and_then(|range| range.GetText(1500))
                .map_err(error)?
                .to_string()
        } else if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        {
            pattern.CurrentValue().map_err(error)?.to_string()
        } else {
            element.CurrentName().map_err(error)?.to_string()
        };
        let end = text
            .char_indices()
            .scan(0, |length, (index, ch)| {
                *length += ch.len_utf16();
                Some((index, *length))
            })
            .find_map(|(index, length)| (length > 1500).then_some(index))
            .unwrap_or(text.len());
        Ok(text[..end].into())
    }
}

fn control_type_name(id: i32) -> &'static str {
    const NAMES: &[&str] = &[
        "Button",
        "Calendar",
        "CheckBox",
        "ComboBox",
        "Edit",
        "Hyperlink",
        "Image",
        "ListItem",
        "List",
        "Menu",
        "MenuBar",
        "MenuItem",
        "ProgressBar",
        "RadioButton",
        "ScrollBar",
        "Slider",
        "Spinner",
        "StatusBar",
        "Tab",
        "TabItem",
        "Text",
        "ToolBar",
        "ToolTip",
        "Tree",
        "TreeItem",
        "Custom",
        "Group",
        "Thumb",
        "DataGrid",
        "DataItem",
        "Document",
        "SplitButton",
        "Window",
        "Pane",
        "Header",
        "HeaderItem",
        "Table",
        "TitleBar",
        "Separator",
        "SemanticZoom",
        "AppBar",
    ];
    id.checked_sub(50000)
        .and_then(|index| NAMES.get(index as usize))
        .copied()
        .unwrap_or("Custom")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::{
        Win32::{
            Foundation::WPARAM,
            System::Threading::GetCurrentThreadId,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, ES_PASSWORD, GetMessageW, MSG,
                PostThreadMessageW, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT,
                WS_CHILD, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
            },
        },
        core::{PCWSTR, w},
    };

    #[test]
    fn snapshot_reads_the_fixture_and_blocks_its_password_control() {
        let (send, receive) = mpsc::sync_channel(0);
        let fixture = std::thread::spawn(move || unsafe {
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Axon tool test"),
                WS_OVERLAPPEDWINDOW,
                20,
                20,
                300,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!("axon fixture text"),
                WS_CHILD | WS_VISIBLE,
                10,
                10,
                200,
                24,
                Some(window),
                None,
                None,
                None,
            )
            .unwrap();
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_PASSWORD as u32),
                10,
                45,
                200,
                24,
                Some(window),
                None,
                None,
                None,
            )
            .unwrap();
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            if send.send((window.0 as isize, GetCurrentThreadId())).is_ok() {
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    DispatchMessageW(&message);
                }
            }
            DestroyWindow(window).unwrap();
        });
        let (handle, thread) = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let output = (|| {
            let mut desktop = Desktop::default();
            let pid = std::process::id();
            desktop.windows.insert(
                "fixture".into(),
                Window {
                    handle,
                    pid,
                    process: process_name(pid)?,
                },
            );
            let snapshot = desktop.snapshot("fixture")?;
            let output: serde_json::Value = serde_json::from_str(&snapshot).map_err(error)?;
            let mut reads = Vec::new();
            for row in output["Elements"]
                .as_array()
                .ok_or("Missing UI Automation controls.")?
            {
                if row["Type"] == "Edit" {
                    let id = row["Ref"].as_str().ok_or("Missing UI Automation ref.")?;
                    reads.push((row["IsPassword"] == true, desktop.read("fixture", Some(id))));
                }
            }
            Ok::<_, String>((output, reads))
        })();
        unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
        fixture.join().unwrap();
        let (output, reads) = output.unwrap();
        assert_eq!(output["Title"], "Axon tool test");
        assert!(reads.iter().any(|(password, result)| !password && result.as_deref() == Ok("axon fixture text")), "{output}");
        assert!(
            reads.iter().any(|(password, result)| *password
                && result
                    .as_ref()
                    .is_err_and(|err| err.contains("require the user"))),
            "{output}"
        );
    }
}
