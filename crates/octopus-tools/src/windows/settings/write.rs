use super::{DESKTOP, PERSONALIZE, THEMES, theme_files, theme_mode, value_at, wallpaper};
use crate::windows::{Apartment, audio_device, undo::Journal, wide, wmi};
use crate::{CHANGE, ToolResult, ToolSet, error, files::absolute, json_result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    ptr,
    time::Duration,
};
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, GetLastError, HLOCAL, LPARAM,
            LocalFree, WPARAM,
        },
        Graphics::Printing::{GetDefaultPrinterW, SetDefaultPrinterW},
        Media::Audio::Endpoints::IAudioEndpointVolume,
        System::{
            Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED},
            Power::{PowerGetActiveScheme, PowerSetActiveScheme},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
                REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
            },
        },
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                HWND_BROADCAST, SMTO_ABORTIFHUNG, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE,
                SPIF_UPDATEINIFILE, SW_SHOWNORMAL, SendMessageTimeoutW, SystemParametersInfoW,
                WM_SETTINGCHANGE,
            },
        },
    },
    core::{GUID, HSTRING, PCWSTR, PWSTR, w},
};

#[derive(Deserialize, JsonSchema)]
struct WallpaperArg {
    path: PathBuf,
    #[serde(default = "fill")]
    style: String,
}
fn fill() -> String {
    "fill".into()
}

#[derive(Deserialize, JsonSchema)]
struct ThemeModeArg {
    mode: String,
    #[serde(default = "both")]
    target: String,
}
fn both() -> String {
    "both".into()
}

#[derive(Deserialize, JsonSchema)]
struct LevelArg {
    level: u8,
}

#[derive(Deserialize, JsonSchema)]
struct VolumeArg {
    level: u8,
    mute: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct PlanArg {
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct PrinterArg {
    name: String,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal) {
    let log = journal.clone();
    set.sync(
        "wallpaper_set",
        "Set a local wallpaper image and its style. Supports undo.",
        CHANGE,
        move |args: WallpaperArg| {
            let path = absolute(&args.path)?;
            if !path.is_file()
                || !path.extension().is_some_and(|ext| {
                    ["jpg", "jpeg", "png", "bmp"]
                        .iter()
                        .any(|value| ext.eq_ignore_ascii_case(value))
                })
            {
                return Err("Choose an existing image file.".into());
            }
            let (style, tile) = match args.style.as_str() {
                "fill" => ("10", "0"),
                "fit" => ("6", "0"),
                "stretch" => ("2", "0"),
                "center" => ("0", "0"),
                "tile" => ("0", "1"),
                _ => return Err("Unsupported wallpaper style.".into()),
            };
            change(&log, "wallpaper_set", "wallpaper", |_| {
                json_result([path.to_string_lossy().as_ref(), style, tile])
            })
        },
    );

    let log = journal.clone();
    set.sync(
        "theme_set_mode",
        "Set light or dark mode for apps, Windows, or both. Supports undo.",
        CHANGE,
        move |args: ThemeModeArg| {
            let light = match args.mode.as_str() {
                "light" => 1,
                "dark" => 0,
                _ => return Err("Invalid mode or target.".into()),
            };
            change(&log, "theme_set_mode", "theme-mode", |previous| {
                let mut mode: [i64; 2] = parse(previous)?;
                match args.target.as_str() {
                    "apps" => mode[0] = light,
                    "windows" => mode[1] = light,
                    "both" => mode = [light, light],
                    _ => return Err("Invalid mode or target.".into()),
                }
                json_result(mode)
            })
        },
    );

    let log = journal.clone();
    set.sync(
        "theme_apply",
        "Apply an installed theme listed by theme_list. Supports undo.",
        CHANGE,
        move |args: crate::files::PathArg| {
            let path = absolute(&args.path)?;
            let path = path.to_string_lossy();
            if !theme_files()?
                .iter()
                .any(|file| file.to_string_lossy().eq_ignore_ascii_case(&path))
            {
                return Err("Use a path from theme_list.".into());
            }
            change(&log, "theme_apply", "theme-file", |previous| {
                if !previous.is_some_and(|previous| Path::new(previous).is_file()) {
                    return Err(
                        "The current theme cannot be restored; no theme change was made.".into(),
                    );
                }
                Ok(path.into_owned())
            })
        },
    );

    let log = journal.clone();
    set.sync(
        "volume_set",
        "Set default output volume 0–100 and optional mute. Supports undo.",
        CHANGE,
        move |args: VolumeArg| {
            check_level(args.level, "Volume")?;
            change(&log, "volume_set", "volume", |previous| {
                let (_, mute) = decode_volume(previous)?;
                encode_volume(f32::from(args.level), args.mute.unwrap_or(mute))
            })
        },
    );

    let log = journal.clone();
    set.sync(
        "brightness_set",
        "Set built-in display brightness from 0–100. Supports undo.",
        CHANGE,
        move |args: LevelArg| {
            check_level(args.level, "Brightness")?;
            change(&log, "brightness_set", "brightness", |_| {
                Ok(args.level.to_string())
            })
        },
    );

    let log = journal.clone();
    set.sync(
        "power_plan_set",
        "Activate a Windows power plan by GUID. Supports undo.",
        CHANGE,
        move |args: PlanArg| {
            let id = Uuid::parse_str(args.id.trim().trim_matches(['(', ')'])).map_err(error)?;
            change(&log, "power_plan_set", "power-plan", |_| Ok(id.to_string()))
        },
    );

    set.sync(
        "printer_set_default",
        "Select an installed printer as the Windows default. Supports undo.",
        CHANGE,
        move |args: PrinterArg| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let conn = wmi::WMIConnection::new().map_err(error)?;
            if !wmi(&conn, "SELECT Name FROM Win32_Printer")?
                .iter()
                .any(|row| row["Name"] == args.name)
            {
                return Err("Printer is not installed.".into());
            }
            change(&journal, "printer_set_default", "default-printer", |_| {
                Ok(args.name)
            })
        },
    );
}

fn change(
    journal: &Journal,
    tool: &str,
    target: &str,
    requested: impl FnOnce(Option<&str>) -> ToolResult,
) -> ToolResult {
    change_setting(
        journal,
        tool,
        target,
        requested,
        || current(target),
        |value| restore(target, value),
    )
}

fn change_setting(
    journal: &Journal,
    tool: &str,
    target: &str,
    requested: impl FnOnce(Option<&str>) -> ToolResult,
    read: impl Fn() -> Result<Option<String>, String>,
    apply: impl Fn(Option<&str>) -> Result<(), String>,
) -> ToolResult {
    journal.transaction(|writer| {
        let previous = read()?;
        let desired = requested(previous.as_deref())?;
        let update = apply(Some(&desired));
        let actual = read()?;
        if (update.is_ok() || actual != previous)
            && let Err(failure) = writer.record("settings", tool, target, previous.clone(), actual.clone())
        {
            apply(previous.as_deref()).map_err(|rollback| format!("Undo journal write failed: {failure}. Restoring the previous setting failed: {rollback}"))?;
            return Err(failure);
        }
        update?;
        Ok(format!(
            "Setting updated and read back: {}. Undo is available.",
            actual.unwrap_or_default()
        ))
    })
}

pub(in crate::windows) fn current(target: &str) -> Result<Option<String>, String> {
    match target {
        "wallpaper" => wallpaper().map(Some),
        "theme-mode" => json_result(theme_mode()?).map(Some),
        "theme-file" => Ok(value_at(THEMES, "CurrentTheme")?
            .as_str()
            .map(str::to_owned)),
        "volume" => with_volume(|volume| unsafe {
            encode_volume(
                volume.GetMasterVolumeLevelScalar().map_err(error)? * 100.0,
                volume.GetMute().map_err(error)?.as_bool(),
            )
        })
        .map(Some),
        "brightness" => brightness().map(|value| Some(value.to_string())),
        "power-plan" => unsafe {
            let mut guid = ptr::null_mut();
            PowerGetActiveScheme(None, &mut guid).ok().map_err(error)?;
            let id = Uuid::from_u128(guid.read().to_u128()).to_string();
            let _ = LocalFree(Some(HLOCAL(guid.cast())));
            Ok(Some(id))
        },
        "default-printer" => default_printer(),
        _ => Err("Unknown setting.".into()),
    }
}

pub(in crate::windows) fn restore(target: &str, value: Option<&str>) -> Result<(), String> {
    match target {
        "wallpaper" => {
            let [path, style, tile]: [String; 3] = parse(value)?;
            let bytes = wide(Path::new(&path))?;
            set_user_values(
                &DESKTOP[5..],
                &[
                    ("WallpaperStyle", REG_SZ, registry_string(&style)),
                    ("TileWallpaper", REG_SZ, registry_string(&tile)),
                ],
            )?;
            unsafe {
                SystemParametersInfoW(
                    SPI_SETDESKWALLPAPER,
                    0,
                    Some(bytes.as_ptr().cast_mut().cast()),
                    SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
                )
            }
            .map_err(error)?;
        }
        "theme-mode" => {
            let [apps, system]: [u32; 2] = parse(value)?;
            set_user_values(
                &PERSONALIZE[5..],
                &[
                    ("AppsUseLightTheme", REG_DWORD, apps.to_le_bytes().to_vec()),
                    (
                        "SystemUsesLightTheme",
                        REG_DWORD,
                        system.to_le_bytes().to_vec(),
                    ),
                ],
            )?;
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    WPARAM(0),
                    LPARAM(w!("ImmersiveColorSet").as_ptr() as isize),
                    SMTO_ABORTIFHUNG,
                    1000,
                    None,
                );
            }
        }
        "theme-file" => {
            let path = Path::new(value.ok_or("Theme file not found.")?);
            if !path.is_file() || !super::theme_file(path) {
                return Err("Theme file not found.".into());
            }
            let path = wide(path)?;
            let _apartment = Apartment::enter(COINIT_APARTMENTTHREADED)?;
            let outcome = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    PCWSTR(path.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if outcome.0 as isize <= 32 {
                return Err(format!("ShellExecuteW failed with {}.", outcome.0 as isize));
            }
            for _ in 0..50 {
                if matches(target, current(target)?.as_deref(), value) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "volume" => {
            let (level, mute) = decode_volume(value)?;
            with_volume(|volume| unsafe {
                volume
                    .SetMasterVolumeLevelScalar(level / 100.0, ptr::null())
                    .map_err(error)?;
                volume.SetMute(mute, ptr::null()).map_err(error)
            })?;
        }
        "brightness" => {
            let level = value
                .ok_or("Missing brightness level.")?
                .parse::<u8>()
                .map_err(error)?;
            check_level(level, "Brightness")?;
            set_brightness(level)?;
        }
        "power-plan" => {
            let id = Uuid::parse_str(value.ok_or("Missing power plan GUID.")?).map_err(error)?;
            let guid = GUID::from_u128(id.as_u128());
            unsafe { PowerSetActiveScheme(None, Some(&guid)) }
                .ok()
                .map_err(error)?;
        }
        "default-printer" => {
            let name = value.map(HSTRING::from);
            let name = name
                .as_ref()
                .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr()));
            unsafe { SetDefaultPrinterW(name) }.ok().map_err(error)?;
        }
        _ => return Err("Unknown setting.".into()),
    }
    if !matches(target, current(target)?.as_deref(), value) {
        return Err(
            "The requested setting was not verified. Check Windows before continuing.".into(),
        );
    }
    Ok(())
}

pub(in crate::windows) fn matches(
    target: &str,
    actual: Option<&str>,
    desired: Option<&str>,
) -> bool {
    if target == "volume" {
        return match (decode_volume(actual), decode_volume(desired)) {
            (Ok((left, lm)), Ok((right, rm))) => lm == rm && (left - right).abs() < 0.5,
            _ => false,
        };
    }
    match (actual, desired) {
        (Some(actual), Some(desired)) => actual.eq_ignore_ascii_case(desired),
        (None, None) => true,
        _ => false,
    }
}

fn parse<T: serde::de::DeserializeOwned>(value: Option<&str>) -> Result<T, String> {
    serde_json::from_str(value.ok_or("Missing setting value.")?).map_err(error)
}

fn check_level(level: u8, field: &str) -> Result<(), String> {
    if level > 100 {
        Err(format!("{field} must be 0-100."))
    } else {
        Ok(())
    }
}

fn registry_string(value: &str) -> Vec<u8> {
    value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn set_user_values(path: &str, values: &[(&str, REG_VALUE_TYPE, Vec<u8>)]) -> Result<(), String> {
    let mut handle = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut handle,
            None,
        )
        .ok()
        .map_err(error)?;
        let result = values.iter().try_for_each(|(name, kind, data)| {
            RegSetValueExW(handle, &HSTRING::from(*name), None, *kind, Some(data))
                .ok()
                .map_err(error)
        });
        let _ = RegCloseKey(handle);
        result
    }
}

fn with_volume<T>(
    operation: impl FnOnce(IAudioEndpointVolume) -> Result<T, String>,
) -> Result<T, String> {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    operation(unsafe { audio_device()?.Activate(CLSCTX_ALL, None) }.map_err(error)?)
}

fn encode_volume(level: f32, mute: bool) -> ToolResult {
    json_result([
        level.to_string(),
        if mute { "True" } else { "False" }.into(),
    ])
}

fn decode_volume(value: Option<&str>) -> Result<(f32, bool), String> {
    let [level, mute]: [String; 2] = parse(value)?;
    let level: f32 = level.parse().map_err(error)?;
    if !(0.0..=100.0).contains(&level) {
        return Err("Volume must be 0-100.".into());
    }
    Ok((
        level,
        mute.to_ascii_lowercase().parse::<bool>().map_err(error)?,
    ))
}

fn default_printer() -> Result<Option<String>, String> {
    let mut size = 0;
    unsafe {
        let _ = GetDefaultPrinterW(None, &mut size);
        match GetLastError() {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_INSUFFICIENT_BUFFER => {}
            status => return Err(error(status.to_hresult())),
        }
        let mut name = vec![0; size as usize];
        GetDefaultPrinterW(Some(PWSTR(name.as_mut_ptr())), &mut size)
            .ok()
            .map_err(error)?;
        PWSTR(name.as_mut_ptr())
            .to_string()
            .map(Some)
            .map_err(error)
    }
}

fn brightness() -> Result<u8, String> {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let connection = wmi::WMIConnection::with_namespace_path(r"root\wmi").map_err(error)?;
    let rows = wmi(
        &connection,
        "SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active=TRUE",
    )?;
    rows.first()
        .and_then(|item| item["CurrentBrightness"].as_u64())
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| "No built-in brightness control is available.".into())
}

fn set_brightness(level: u8) -> Result<(), String> {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    #[derive(Deserialize)]
    #[serde(rename = "WmiMonitorBrightnessMethods")]
    struct Monitor {
        #[serde(rename = "__PATH")]
        path: String,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Input {
        timeout: u32,
        brightness: u8,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Output {
        return_value: u32,
    }

    let connection = wmi::WMIConnection::with_namespace_path(r"root\wmi").map_err(error)?;
    let monitors: Vec<Monitor> = connection
        .raw_query("SELECT * FROM WmiMonitorBrightnessMethods WHERE Active=TRUE")
        .map_err(error)?;
    if monitors.is_empty() {
        return Err("No built-in brightness control is available.".into());
    }
    for monitor in monitors {
        let response: Output = connection
            .exec_instance_method::<Monitor, _>(
                monitor.path,
                "WmiSetBrightness",
                Input {
                    timeout: 1,
                    brightness: level,
                },
            )
            .map_err(error)?;
        if response.return_value != 0 {
            return Err(format!(
                "WmiSetBrightness failed with {}.",
                response.return_value
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
