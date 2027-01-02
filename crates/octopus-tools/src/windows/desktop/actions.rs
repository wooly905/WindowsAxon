use super::{Apartment, Desktop, WindowArg, automation, guard_element, window_pid};
use crate::{CHANGE, DANGER, SENSITIVE, ToolResult, ToolRisk, ToolSet, error};
use image::{DynamicImage, ImageFormat, RgbaImage};
use octopus_core::agent::ToolOutput;
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        System::Com::COINIT_MULTITHREADED,
        UI::{
            Accessibility::{
                IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
                IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
                IUIAutomationValuePattern, UIA_InvokePatternId, UIA_SelectionItemPatternId,
                UIA_TogglePatternId, UIA_ValuePatternId,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_MENU, VK_SHIFT,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowRect, IsIconic, IsWindow,
                PostMessageW, SetCursorPos, WM_CLOSE, WindowFromPoint,
            },
        },
    },
    core::BSTR,
};

#[derive(Deserialize, JsonSchema)]
struct Reference {
    reference: String,
}
#[derive(Deserialize, JsonSchema)]
struct Text {
    reference: String,
    text: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Keys {
    window_id: String,
    keys: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Drag {
    reference: String,
    start_x: f64,
    start_y: f64,
    end_x: f64,
    end_y: f64,
}

pub(super) fn register(set: &mut ToolSet, desktop: Arc<Mutex<Desktop>>) {
    let state = desktop.clone();
    set.sync(
        "ui_click",
        "Activate a visible control from the last ui_snapshot.",
        DANGER,
        move |args: Reference| {
            state
                .lock()
                .map_err(error)?
                .with_ref(&args.reference, click)
        },
    );
    let state = desktop.clone();
    set.sync(
        "ui_type",
        "Set text in a visible editable control. Protected fields are blocked.",
        CHANGE,
        move |args: Text| {
            state
                .lock()
                .map_err(error)?
                .with_ref(&args.reference, |window, element| {
                    type_text(window, element, &args.text)
                })
        },
    );
    let state = desktop.clone();
    set.sync(
        "ui_press_keys",
        "Send one approved shortcut to a listed foreground window.",
        ToolRisk {
            policy_driven: true,
            ..DANGER
        },
        move |args: Keys| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let automation = automation()?;
            let (window, _, _) = state
                .lock()
                .map_err(error)?
                .root(&args.window_id, &automation)?;
            let focused = unsafe { automation.GetFocusedElement() }.map_err(error)?;
            if unsafe { focused.CurrentProcessId() }.map_err(error)? as u32 != window_pid(window) {
                return Err("The listed window does not own the focused control.".into());
            }
            guard_element(&focused)?;
            shortcut(window, &args.keys)?;
            Ok("Shortcut sent. Verify the window state.".into())
        },
    );
    let state = desktop.clone();
    set.sync(
        "ui_drag",
        "Drag inside a visible control with coordinates from 0 through 1000.",
        DANGER,
        move |args: Drag| {
            state
                .lock()
                .map_err(error)?
                .with_ref(&args.reference, |window, element| {
                    let rect = unsafe { element.CurrentBoundingRectangle() }.map_err(error)?;
                    drag(
                        window,
                        point(rect, args.start_x, args.start_y)?,
                        point(rect, args.end_x, args.end_y)?,
                    )?;
                    Ok("Drag sent. Verify the window state.".into())
                })
        },
    );
    let state = desktop.clone();
    set.sync("ui_close_window", "Request normal window closure and preserve save prompts.",
        ToolRisk { policy_driven: true, ..DANGER },
        move |args: WindowArg| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let (window, pid, _) = state.lock().map_err(error)?.root(&args.window_id, &automation()?)?;
            unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) }.map_err(error)?;
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end {
                if !unsafe { IsWindow(Some(window)) }.as_bool() || window_pid(window) != pid {
                    return Ok("Window closure verified.".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err("Close was requested. The window is still open and may be waiting for a save prompt.".into())
        });
    set.sync_output(
        "ui_screenshot",
        "Capture one listed window as a PNG image.",
        SENSITIVE,
        move |args: WindowArg| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let (window, _, root) = desktop
                .lock()
                .map_err(error)?
                .root(&args.window_id, &automation()?)?;
            let title = unsafe { root.CurrentName() }.map_err(error)?;
            let image = screenshot(window)?;
            let (width, height) = (image.width(), image.height());
            let mut png = Cursor::new(Vec::new());
            image.write_to(&mut png, ImageFormat::Png).map_err(error)?;
            Ok(ToolOutput {
                text: format!("Screenshot of {title}, {width}×{height} pixels."),
                png_images: vec![png.into_inner()],
            })
        },
    );
}

impl Desktop {
    fn with_ref(
        &self,
        reference: &str,
        action: impl FnOnce(HWND, &IUIAutomationElement) -> ToolResult,
    ) -> ToolResult {
        let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
        let automation: IUIAutomation = automation()?;
        let (id, _) = self
            .references
            .get(reference)
            .ok_or("Take a new ui_snapshot.")?;
        let (window, pid, root) = self.root(id, &automation)?;
        let element = self.find_ref(id, reference, &automation, pid, &root)?;
        guard_element(&element)?;
        if !unsafe { element.CurrentIsEnabled() }
            .map_err(error)?
            .as_bool()
        {
            return Err("The control is disabled.".into());
        }
        action(window, &element)
    }
}

pub(super) fn click(window: HWND, element: &IUIAutomationElement) -> ToolResult {
    unsafe {
        if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
        {
            pattern.Invoke().map_err(error)?;
        } else if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        {
            pattern.Toggle().map_err(error)?;
        } else if let Ok(pattern) = element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
        {
            pattern.Select().map_err(error)?;
        } else {
            let point = point(
                element.CurrentBoundingRectangle().map_err(error)?,
                500.,
                500.,
            )?;
            drag(window, point, point)?;
        }
    }
    Ok("Control activated. Take a new snapshot to verify.".into())
}

fn type_text(window: HWND, element: &IUIAutomationElement, text: &str) -> ToolResult {
    if text.len() > 64 * 1024 || text.contains('\0') {
        return Err("Invalid control text.".into());
    }
    unsafe {
        if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        {
            if pattern.CurrentIsReadOnly().map_err(error)?.as_bool() {
                return Err("Control is read-only.".into());
            }
            pattern.SetValue(&BSTR::from(text)).map_err(error)?;
            if pattern.CurrentValue().map_err(error)? != text {
                return Err("Control text could not be verified.".into());
            }
            return Ok("Control text verified.".into());
        }
        if element.CurrentControlType().map_err(error)?
            != windows::Win32::UI::Accessibility::UIA_EditControlTypeId
        {
            return Err("The control is not editable.".into());
        }
        foreground(window)?;
        element.SetFocus().map_err(error)?;
        let automation = automation()?;
        let focus = automation.GetFocusedElement().map_err(error)?;
        if !automation
            .CompareElements(element, &focus)
            .map_err(error)?
            .as_bool()
        {
            return Err("The requested control did not receive focus.".into());
        }
        guard_element(&focus)?;
        shortcut(window, "Ctrl+A")?;
        unicode_text(window, text)?;
    }
    Ok("Text sent. Read the control to verify.".into())
}

pub(super) fn foreground(window: HWND) -> Result<(), String> {
    if unsafe { GetForegroundWindow() } != window
        || unsafe {
            GetAsyncKeyState(VK_CONTROL.0.into()) < 0
                && GetAsyncKeyState(VK_MENU.0.into()) < 0
                && GetAsyncKeyState(0x51) < 0
        }
    {
        return Err(
            "Input stopped because the foreground changed or Ctrl+Alt+Q was pressed.".into(),
        );
    }
    Ok(())
}

pub(super) fn key(value: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(value),
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                ..KEYBDINPUT::default()
            },
        },
    }
}

pub(super) fn input(events: &[INPUT]) -> Result<(), String> {
    if unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) } != events.len() as u32 {
        return Err("Windows refused the desktop input.".into());
    }
    Ok(())
}

pub(super) fn shortcut(window: HWND, keys: &str) -> Result<(), String> {
    let key_name = keys
        .rsplit('+')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let code = match key_name.as_str() {
        "enter" => 13,
        "tab" => 9,
        "escape" | "esc" => 27,
        "space" => 32,
        "backspace" => 8,
        "delete" => 46,
        "home" => 36,
        "end" => 35,
        "pageup" => 33,
        "pagedown" => 34,
        "left" | "arrowleft" => 37,
        "up" | "arrowup" => 38,
        "right" | "arrowright" => 39,
        "down" | "arrowdown" => 40,
        value if value.len() == 1 && value.as_bytes()[0].is_ascii_alphanumeric() => {
            value.as_bytes()[0].to_ascii_uppercase().into()
        }
        value if value.starts_with('f') => value[1..]
            .parse::<u16>()
            .ok()
            .filter(|n| (1..=12).contains(n))
            .map(|n| n + 111)
            .ok_or("Unsupported key.")?,
        _ => return Err("Unsupported shortcut key.".into()),
    };
    let mut mods = Vec::new();
    if let Some((prefix, _)) = keys.rsplit_once('+') {
        for modifier in prefix.split('+') {
            let code = match modifier.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => VK_CONTROL.0,
                "shift" => VK_SHIFT.0,
                "alt" => VK_MENU.0,
                _ => return Err("Unsupported shortcut modifier.".into()),
            };
            if !mods.contains(&code) {
                mods.push(code);
            }
        }
    }
    foreground(window)?;
    let mut down: Vec<_> = mods.iter().map(|code| key(*code, false)).collect();
    down.push(key(code, false));
    let up: Vec<_> = std::iter::once(code)
        .chain(mods.into_iter().rev())
        .map(|code| key(code, true))
        .collect();
    down.extend_from_slice(&up);
    input(&down).inspect_err(|_| {
        let _ = input(&up);
    })
}

pub(super) fn point(rect: RECT, x: f64, y: f64) -> Result<POINT, String> {
    if !(0. ..=1000.).contains(&x)
        || !(0. ..=1000.).contains(&y)
        || rect.right <= rect.left
        || rect.bottom <= rect.top
    {
        return Err("Invalid drag location or control bounds.".into());
    }
    Ok(POINT {
        x: rect.left + ((rect.right - rect.left - 1) as f64 * x / 1000.).round() as i32,
        y: rect.top + ((rect.bottom - rect.top - 1) as f64 * y / 1000.).round() as i32,
    })
}

pub(super) fn drag(window: HWND, start: POINT, end: POINT) -> Result<(), String> {
    stroke(window, &[start, end])
}

pub(super) fn stroke(window: HWND, points: &[POINT]) -> Result<(), String> {
    let move_to = |point| {
        foreground(window)?;
        let under = unsafe { WindowFromPoint(point) };
        if unsafe { GetAncestor(under, GA_ROOT) } != window {
            return Err("The control is covered by another window.".into());
        }
        unsafe { SetCursorPos(point.x, point.y) }.map_err(error)
    };
    let button = |up| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: if up {
                    MOUSEEVENTF_LEFTUP
                } else {
                    MOUSEEVENTF_LEFTDOWN
                },
                ..MOUSEINPUT::default()
            },
        },
    };
    move_to(points[0])?;
    input(&[button(false)])?;
    let movement = points.windows(2).try_for_each(|pair| {
        let [start, end] = pair else { unreachable!() };
        let steps = if points.len() > 12 { 2 } else { 12 };
        (1..=steps).try_for_each(|step| {
            std::thread::sleep(Duration::from_millis(8));
            move_to(POINT {
                x: start.x + (end.x - start.x) * step / steps,
                y: start.y + (end.y - start.y) * step / steps,
            })
        })
    });
    let released = input(&[button(true)]);
    movement.and(released)
}

pub(super) fn unicode_text(window: HWND, text: &str) -> Result<(), String> {
    if text.len() > 64 * 1024 || text.contains('\0') {
        return Err("Invalid input text.".into());
    }
    for unit in text.encode_utf16() {
        foreground(window)?;
        let mut down = key(0, false);
        down.Anonymous.ki.wScan = unit;
        down.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE;
        let mut up = key(0, true);
        up.Anonymous.ki.wScan = unit;
        up.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
        input(&[down, up])?;
    }
    Ok(())
}

fn screenshot(window: HWND) -> Result<DynamicImage, String> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.map_err(error)?;
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    if width <= 0
        || height <= 0
        || i64::from(width) * i64::from(height) > 32 * 1024 * 1024
        || unsafe { IsIconic(window) }.as_bool()
    {
        return Err("The window is minimized or has invalid screenshot dimensions.".into());
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("Could not open a display device context.".into());
        }
        let dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let result = (|| {
            if dc.is_invalid() || bitmap.is_invalid() {
                return Err("Could not allocate a screenshot.".into());
            }
            let previous = SelectObject(dc, bitmap.into());
            let shown = PrintWindow(window, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
            SelectObject(dc, previous);
            if !shown {
                return Err("Windows could not capture this window.".into());
            }
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = std::mem::size_of_val(&info.bmiHeader) as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB.0;
            let mut pixels = vec![0u8; width as usize * height as usize * 4];
            if GetDIBits(
                dc,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            ) != height
            {
                return Err("Windows could not read the captured pixels.".into());
            }
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            let img =
                RgbaImage::from_raw(width as u32, height as u32, pixels).ok_or("Invalid image.")?;
            let image = DynamicImage::ImageRgba8(img);
            Ok(if width > 1280 || height > 1280 {
                image.thumbnail(1280, 1280)
            } else {
                image
            })
        })();
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        result
    }
}
