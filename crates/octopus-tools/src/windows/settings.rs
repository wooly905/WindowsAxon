use super::registry::value_at;
use crate::{NoArgs, READ, ToolResult, ToolSet, error, json_result};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};
use windows::Win32::{
    System::{
        Com::CoTaskMemFree,
        SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW},
        Threading::CREATE_NO_WINDOW,
    },
    UI::Shell::{FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath},
};

const THEMES: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes";
const PERSONALIZE: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
const DESKTOP: &str = r"HKCU\Control Panel\Desktop";

mod write;
pub(super) use write::{current, matches, restore};

pub(super) fn register(set: &mut ToolSet, journal: super::undo::Journal) {
    set.sync(
        "wallpaper_get",
        "Read the current wallpaper path and style values.",
        READ,
        |_: NoArgs| wallpaper(),
    );
    set.sync(
        "theme_get",
        "Read apps and Windows light-mode values and the current theme file.",
        READ,
        |_: NoArgs| theme(),
    );
    set.sync(
        "theme_list",
        "List installed Windows and current-user theme files.",
        READ,
        |_: NoArgs| themes(),
    );
    set.sync(
        "power_plan_list",
        "Read available Windows power plan GUIDs and names.",
        READ,
        |_: NoArgs| power_plans(),
    );
    write::register(set, journal);
}

fn wallpaper() -> ToolResult {
    let path = value_at(DESKTOP, "Wallpaper")?;
    let style = value_at(DESKTOP, "WallpaperStyle")?;
    let tile = value_at(DESKTOP, "TileWallpaper")?;
    json_result([
        path.as_str().unwrap_or(""),
        style.as_str().unwrap_or("0"),
        tile.as_str().unwrap_or("0"),
    ])
}

fn theme() -> ToolResult {
    let mode = json_result(theme_mode()?)?;
    json_result(json!({"Mode": mode, "File": value_at(THEMES, "CurrentTheme")?}))
}

fn theme_mode() -> Result<[i64; 2], String> {
    let light = |key| -> Result<i64, String> {
        Ok(match value_at(PERSONALIZE, key)? {
            Value::Number(number) => number.as_i64().unwrap_or(1),
            Value::String(number) => number.parse().map_err(error)?,
            _ => 1,
        })
    };
    Ok([light("AppsUseLightTheme")?, light("SystemUsesLightTheme")?])
}

pub(super) fn windows_path(get: impl Fn(&mut [u16]) -> u32) -> Result<PathBuf, String> {
    let mut buffer = vec![0u16; 260];
    loop {
        let used = get(&mut buffer) as usize;
        if used == 0 {
            return Err(error(windows::core::Error::from_thread()));
        }
        if used < buffer.len() {
            return Ok(OsString::from_wide(&buffer[..used]).into());
        }
        buffer.resize(used + 1, 0);
    }
}

fn themes() -> ToolResult {
    json_result(theme_files()?)
}

fn theme_files() -> Result<Vec<PathBuf>, String> {
    let windows = windows_path(|buffer| unsafe { GetWindowsDirectoryW(Some(buffer)) })?;
    let app_data = unsafe {
        let location = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG(0), None)
            .map_err(error)?;
        let data = OsString::from_wide(location.as_wide());
        CoTaskMemFree(Some(location.0.cast()));
        PathBuf::from(data)
    };
    let mut themes = Vec::new();
    let mut directories = vec![
        windows.join(r"Resources\Themes"),
        app_data.join(r"Microsoft\Windows\Themes"),
    ];
    while let Some(folder) = directories.pop() {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(failure)
                if matches!(
                    failure.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(failure) => return Err(error(failure)),
        };
        for entry in entries {
            let entry = entry.map_err(error)?;
            let file_type = entry.file_type().map_err(error)?;
            if file_type.is_dir() {
                use std::os::windows::fs::MetadataExt;
                if entry.metadata().map_err(error)?.file_attributes() & 0x400 == 0 {
                    directories.push(entry.path());
                }
            } else if file_type.is_file() && theme_file(&entry.path()) {
                themes.push(entry.path());
            }
        }
    }
    Ok(themes)
}

fn theme_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("theme"))
}

fn power_plans() -> ToolResult {
    let system = windows_path(|buffer| unsafe { GetSystemDirectoryW(Some(buffer)) })?;
    let output = Command::new(system.join("powercfg.exe"))
        .arg("/list")
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(error)?;
    if !output.status.success() {
        return Err(format!("powercfg.exe failed with {}.", output.status));
    }
    decode_console(&output.stdout)
}

fn decode_console(bytes: &[u8]) -> ToolResult {
    use windows::Win32::Globalization::{
        CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar,
    };
    if bytes.is_empty() {
        return Ok(String::new());
    }
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let length = unsafe { MultiByteToWideChar(CP_OEMCP, flags, bytes, None) };
    if length == 0 {
        return Err(error(windows::core::Error::from_thread()));
    }
    let mut text = vec![0u16; length as usize];
    let length = unsafe { MultiByteToWideChar(CP_OEMCP, flags, bytes, Some(&mut text)) };
    if length == 0 {
        return Err(error(windows::core::Error::from_thread()));
    }
    String::from_utf16(&text[..length as usize]).map_err(error)
}
