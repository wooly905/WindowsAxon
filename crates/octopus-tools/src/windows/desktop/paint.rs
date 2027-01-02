use super::{
    Apartment, Desktop,
    actions::{click, drag, input, key, point, shortcut, stroke, unicode_text},
    automation, guard_element, walk,
};
use crate::{DANGER, ToolResult, ToolSet, error, files::writable};
use image::{ImageFormat, ImageReader};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::COINIT_MULTITHREADED,
        UI::Accessibility::{
            IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
            IUIAutomationRangeValuePattern, IUIAutomationSelectionItemPattern,
            IUIAutomationValuePattern, UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
            UIA_ComboBoxControlTypeId, UIA_EditControlTypeId, UIA_ExpandCollapsePatternId,
            UIA_GroupControlTypeId, UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId,
            UIA_RangeValuePatternId, UIA_SelectionItemPatternId, UIA_SliderControlTypeId,
            UIA_ValuePatternId, UIA_WindowControlTypeId,
        },
    },
    core::BSTR,
};

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Canvas {
    window_id: String,
    width: Option<u32>,
    height: Option<u32>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Shape {
    window_id: String,
    shape: String,
    start_x: f64,
    start_y: f64,
    end_x: f64,
    end_y: f64,
    color: Option<String>,
    size: Option<u32>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Free {
    window_id: String,
    points: Vec<[f64; 2]>,
    color: Option<String>,
    size: Option<u32>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Text {
    window_id: String,
    text: String,
    x: f64,
    y: f64,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Save {
    window_id: String,
    path: PathBuf,
}

pub(super) fn register(set: &mut ToolSet, desktop: Arc<Mutex<Desktop>>, skills: Option<PathBuf>) {
    let state = desktop.clone();
    set.sync(
        "paint_new_canvas",
        "Open a new Paint canvas. Optional width and height are in pixels.",
        DANGER,
        move |args: Canvas| {
            with_paint(&state, &args.window_id, |paint| {
                paint.create(args.width, args.height)
            })
        },
    );
    let state = desktop.clone();
    set.sync(
        "paint_draw_shape",
        "Draw a line, rectangle, oval, circle, triangle or arrow on the Paint canvas.",
        DANGER,
        move |args: Shape| with_paint(&state, &args.window_id, |paint| paint.shape(&args)),
    );
    let state = desktop.clone();
    set.sync(
        "paint_draw_free",
        "Draw a Paint pencil path with 2–500 coordinate pairs from 0 through 1000.",
        DANGER,
        move |args: Free| with_paint(&state, &args.window_id, |paint| paint.free(&args)),
    );
    let state = desktop.clone();
    set.sync(
        "paint_add_text",
        "Place text on the visible Paint canvas at coordinates from 0 through 1000.",
        DANGER,
        move |args: Text| with_paint(&state, &args.window_id, |paint| paint.text(&args)),
    );
    set.sync(
        "paint_save",
        "Save the selected Paint image to a new absolute path and verify its format.",
        DANGER,
        move |args: Save| {
            if !args.path.is_absolute() {
                return Err("Choose an absolute output path.".into());
            }
            let path = writable(&args.path, skills.as_deref())?;
            if path.exists() || !path.parent().is_some_and(Path::is_dir) {
                return Err("Choose an unused file name in an existing folder.".into());
            }
            with_paint(&desktop, &args.window_id, |paint| paint.save(&path))
        },
    );
}

struct Paint {
    window: HWND,
    root: IUIAutomationElement,
    uia: IUIAutomation,
    pid: u32,
}

fn with_paint(
    state: &Mutex<Desktop>,
    window_id: &str,
    work: impl FnOnce(Paint) -> ToolResult,
) -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let uia = automation()?;
    let state = state.lock().map_err(error)?;
    if !state
        .windows
        .get(window_id)
        .is_some_and(|window| window.process.eq_ignore_ascii_case("mspaint"))
    {
        return Err("Select a Paint window with ui_list_windows.".into());
    }
    let (window, pid, root) = state.root(window_id, &uia)?;
    work(Paint {
        window,
        root,
        pid,
        uia,
    })
}

fn delay() {
    std::thread::sleep(Duration::from_millis(300));
}

impl Paint {
    fn find(
        &self,
        root: &IUIAutomationElement,
        mut matches: impl FnMut(&str, &str, UIA_CONTROLTYPE_ID) -> bool,
    ) -> Result<Option<IUIAutomationElement>, String> {
        let walker = unsafe { self.uia.ControlViewWalker() }.map_err(error)?;
        let mut item = None;
        walk(&walker, root, self.pid, |element| {
            let (name, id, kind) = unsafe {
                (
                    element.CurrentName().map_err(error)?,
                    element.CurrentAutomationId().map_err(error)?,
                    element.CurrentControlType().map_err(error)?,
                )
            };
            if matches(&name.to_string(), &id.to_string(), kind) {
                item = Some(element.clone());
            }
            Ok(item.is_some())
        })?;
        Ok(item)
    }

    fn control(
        &self,
        root: &IUIAutomationElement,
        name: &str,
        id: &str,
        kind: Option<UIA_CONTROLTYPE_ID>,
    ) -> Result<IUIAutomationElement, String> {
        self.find(root, |actual, control_id, control_kind| {
            kind.is_none_or(|kind| kind == control_kind)
                && ((!id.is_empty() && id == control_id)
                    || (!name.is_empty()
                        && (actual.trim_end_matches(':').eq_ignore_ascii_case(name)
                            || actual.starts_with(&format!("{name}:")))))
        })
        .and_then(|control| {
            control.ok_or_else(|| format!("Paint control '{name}' is unavailable."))
        })
    }

    fn press(&self, element: IUIAutomationElement) -> Result<(), String> {
        guard_element(&element)?;
        click(self.window, &element).map(|_| ())
    }

    fn canvas(&self) -> Result<(IUIAutomationElement, RECT), String> {
        let canvas = self.control(&self.root, "Canvas", "image", None)?;
        let (bounds, window) = unsafe {
            (
                canvas.CurrentBoundingRectangle(),
                self.root.CurrentBoundingRectangle(),
            )
        };
        let (bounds, window) = (bounds.map_err(error)?, window.map_err(error)?);
        if bounds.top < window.top
            || bounds.bottom > window.bottom
            || bounds.left < window.left
            || bounds.right > window.right
            || bounds.right <= bounds.left
            || bounds.bottom <= bounds.top
        {
            return Err("Fit the entire Paint canvas in the window before drawing.".into());
        }
        Ok((canvas, bounds))
    }

    fn create(&self, width: Option<u32>, height: Option<u32>) -> ToolResult {
        if width
            .into_iter()
            .chain(height)
            .any(|value| !(1..=10000).contains(&value))
        {
            return Err("Dimensions must be 1–10000.".into());
        }
        shortcut(self.window, "Ctrl+N")?;
        delay();
        if self
            .find(&self.root, |name, _, kind| {
                kind == UIA_WindowControlTypeId && name.to_lowercase().contains("save")
            })?
            .is_some()
        {
            return Err("Paint is waiting for a save prompt.".into());
        }
        if width.is_some() || height.is_some() {
            shortcut(self.window, "Ctrl+E")?;
            delay();
            for (dimension, id, value) in [
                ("Width", "WidthTextBox", width),
                ("Height", "HeightTextBox", height),
            ] {
                if let Some(value) = value {
                    set_value(
                        &self.control(&self.root, dimension, id, Some(UIA_EditControlTypeId))?,
                        &value.to_string(),
                    )?;
                }
            }
            self.press(self.control(&self.root, "OK", "", Some(UIA_ButtonControlTypeId))?)?;
            delay();
        }
        self.canvas()?;
        Ok("New-image request sent and Paint canvas found.".into())
    }

    fn style(&self, color: Option<&str>, size: Option<u32>) -> Result<(), String> {
        if let Some(color) = color {
            let group = self.control(&self.root, "Colors", "", Some(UIA_GroupControlTypeId))?;
            self.press(self.control(&group, color, "", Some(UIA_ListItemControlTypeId))?)?;
        }
        if let Some(size) = size {
            if !(1..=100).contains(&size) {
                return Err("Brush size must be 1–100.".into());
            }
            if let Ok(slider) = self.control(&self.root, "Size", "", Some(UIA_SliderControlTypeId))
            {
                let range = unsafe {
                    slider.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(
                        UIA_RangeValuePatternId,
                    )
                }
                .map_err(error)?;
                unsafe { range.SetValue(f64::from(size)) }.map_err(error)?;
            } else {
                let menu = self.control(&self.root, "Size", "", Some(UIA_ButtonControlTypeId))?;
                self.press(menu)?;
                delay();
                let id = format!("Size{size}");
                self.press(self.control(&self.root, "", &id, Some(UIA_MenuItemControlTypeId))?)?;
            }
        }
        Ok(())
    }

    fn shape(&self, args: &Shape) -> ToolResult {
        let tool = match args.shape.as_str() {
            "line" => "Line",
            "rectangle" => "Rectangle",
            "oval" | "circle" => "Oval",
            "triangle" => "Triangle",
            "arrow" => "Right arrow",
            _ => return Err("Unsupported Paint shape.".into()),
        };
        self.press(self.control(&self.root, tool, "", Some(UIA_ButtonControlTypeId))?)?;
        self.style(args.color.as_deref(), args.size)?;
        let (_, rect) = self.canvas()?;
        let points = [
            point(rect, args.start_x, args.start_y)?,
            point(rect, args.end_x, args.end_y)?,
        ];
        if args.shape == "circle" {
            input(&[key(16, false)])?;
        }
        let draw = stroke(self.window, &points);
        if args.shape == "circle" {
            let _ = input(&[key(16, true)]);
        }
        draw?;
        Ok("Shape input sent to Paint.".into())
    }

    fn free(&self, args: &Free) -> ToolResult {
        if !(2..=500).contains(&args.points.len()) {
            return Err("Use 2–500 coordinate pairs.".into());
        }
        self.press(self.control(
            &self.root,
            "Pencil",
            "PencilTool",
            Some(UIA_ButtonControlTypeId),
        )?)?;
        self.style(args.color.as_deref(), args.size)?;
        let rect = self.verified_tool("Pencil")?;
        let points = args
            .points
            .iter()
            .map(|[x, y]| point(rect, *x, *y))
            .collect::<Result<Vec<_>, _>>()?;
        stroke(self.window, &points)?;
        Ok("Freehand input sent to Paint.".into())
    }

    fn verified_tool(&self, tool: &str) -> Result<RECT, String> {
        for _ in 0..15 {
            let (canvas, rect) = self.canvas()?;
            if unsafe { canvas.CurrentName() }
                .map_err(error)?
                .to_string()
                .to_lowercase()
                .contains(&tool.to_lowercase())
            {
                return Ok(rect);
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        Err(format!("Paint did not activate {tool}."))
    }

    fn text(&self, args: &Text) -> ToolResult {
        self.press(self.control(&self.root, "Text", "", Some(UIA_ButtonControlTypeId))?)?;
        let bounds = self.verified_tool("Text")?;
        drag(
            self.window,
            point(bounds, args.x, args.y)?,
            point(
                bounds,
                (args.x + 300.).min(1000.),
                (args.y + 100.).min(1000.),
            )?,
        )?;
        delay();
        unicode_text(self.window, &args.text)?;
        Ok("Text input sent to Paint.".into())
    }

    fn save(&self, path: &Path) -> ToolResult {
        let (name, format) = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => ("PNG", ImageFormat::Png),
            "jpg" | "jpeg" => ("JPEG", ImageFormat::Jpeg),
            "bmp" => ("24-bit Bitmap", ImageFormat::Bmp),
            "gif" => ("GIF", ImageFormat::Gif),
            "tif" | "tiff" => ("TIFF", ImageFormat::Tiff),
            _ => return Err("Use PNG, JPEG, BMP, GIF, or TIFF.".into()),
        };
        self.press(self.control(
            &self.root,
            "Pencil",
            "PencilTool",
            Some(UIA_ButtonControlTypeId),
        )?)?;
        shortcut(self.window, "Ctrl+Shift+S")?;
        delay();
        let dialog = self
            .find(&self.root, |label, _, kind| {
                kind == UIA_WindowControlTypeId && label.eq_ignore_ascii_case("Save As")
            })?
            .ok_or("Paint's Save As dialog did not open.")?;
        let combo = self.control(
            &dialog,
            "Save as type",
            "FileTypeControlHost",
            Some(UIA_ComboBoxControlTypeId),
        )?;
        let expand = unsafe {
            combo.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )
        }
        .map_err(error)?;
        unsafe { expand.Expand() }.map_err(error)?;
        let selected = (|| {
            let item = self
                .find(&combo, |label, _, kind| {
                    kind == UIA_ListItemControlTypeId && label.starts_with(name)
                })?
                .ok_or("Paint does not offer this format.")?;
            let selection = unsafe {
                item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            }
            .map_err(error)?;
            unsafe { selection.Select() }.map_err(error)
        })();
        let _ = unsafe { expand.Collapse() };
        selected?;
        let name = path.to_str().ok_or("The path must be valid Unicode.")?;
        set_value(
            &self.control(&dialog, "File name", "1001", Some(UIA_EditControlTypeId))?,
            name,
        )?;
        if path.exists() {
            return Err("The destination already exists.".into());
        }
        self.press(self.control(&dialog, "Save", "1", Some(UIA_ButtonControlTypeId))?)?;
        for _ in 0..50 {
            if let Ok(reader) = ImageReader::open(path)
                && reader.with_guessed_format().map_err(error)?.format() == Some(format)
            {
                return Ok(format!("Paint file and image format verified: {name}."));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("Paint did not produce the expected file. Check its save dialog.".into())
    }
}

fn set_value(element: &IUIAutomationElement, value: &str) -> Result<(), String> {
    guard_element(element)?;
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            .map_err(error)?;
    unsafe { pattern.SetValue(&BSTR::from(value)) }.map_err(error)?;
    if unsafe { pattern.CurrentValue() }.map_err(error)? != value {
        return Err("Paint did not retain the requested value.".into());
    }
    Ok(())
}
