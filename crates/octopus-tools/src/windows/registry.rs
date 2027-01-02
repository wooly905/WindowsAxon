use super::undo::Journal;
use crate::{DANGER, READ, ToolResult, ToolSet, error, json_result};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
        },
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE,
            REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_NONE, REG_OPTION_NON_VOLATILE,
            REG_QWORD, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
            RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
    },
    core::HSTRING,
};

#[derive(Deserialize, JsonSchema)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct WriteArgs {
    path: String,
    name: String,
    r#type: String,
    value: Value,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal) {
    set.sync(
        "registry_read",
        "Read one HKCU or HKLM registry value with its type and unexpanded value.",
        READ,
        read,
    );
    let writes = journal.clone();
    set.sync(
        "registry_set_value",
        "Set one current-user registry value. Policy keys are blocked. Undo is available.",
        DANGER,
        move |args: WriteArgs| {
            let target = target(&args.path, &args.name)?;
            if !matches!(
                args.r#type.as_str(),
                "REG_SZ" | "REG_EXPAND_SZ" | "REG_DWORD" | "REG_QWORD" | "REG_MULTI_SZ"
            ) {
                return Err("Unsupported registry value type.".into());
            }
            let next = json!({"Type": args.r#type, "Value": args.value}).to_string();
            mutate(&writes, "registry_set_value", &target, Some(&next))
        },
    );
    set.sync(
        "registry_delete_value",
        "Delete one current-user registry value. Undo is available.",
        DANGER,
        move |args: ReadArgs| {
            mutate(
                &journal,
                "registry_delete_value",
                &target(&args.path, &args.name)?,
                None,
            )
        },
    );
}

fn target(path: &str, name: &str) -> Result<String, String> {
    let path = path.replace('/', "\\");
    validate(&path, name, true)?;
    serde_json::to_string(&[path.as_str(), name]).map_err(error)
}

fn mutate(journal: &Journal, tool: &str, target: &str, value: Option<&str>) -> ToolResult {
    journal.transaction(|writer| {
        let previous = current(target)?;
        if previous.is_none() && value.is_none() {
            return Err("The value does not exist.".into());
        }
        restore(target, value)?;
        writer
            .record("registry", tool, target, previous.clone(), current(target)?)
            .inspect_err(|_| {
                let _ = restore(target, previous.as_deref());
            })?;
        Ok("Registry value updated. Undo is available.".into())
    })
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn missing(status: WIN32_ERROR) -> bool {
    matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
}

fn read(args: ReadArgs) -> ToolResult {
    let path = args.path.replace('/', "\\");
    let (root, path) = validate(&path, &args.name, false)?;
    let mut handle = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            root,
            &HSTRING::from(path),
            None,
            KEY_QUERY_VALUE,
            &mut handle,
        )
    };
    if missing(status) {
        return Ok("null".into());
    }
    status.ok().map_err(error)?;
    query(Key(handle), &args.name)
}

fn validate<'a>(path: &'a str, name: &str, writing: bool) -> Result<(HKEY, &'a str), String> {
    let (root, path) = path.split_once('\\').ok_or("Use HKCU\\key or HKLM\\key.")?;
    let root = match root {
        "HKCU" => HKEY_CURRENT_USER,
        "HKLM" if !writing => HKEY_LOCAL_MACHINE,
        "HKLM" => return Err("Writes are allowed only under HKCU.".into()),
        _ => return Err("Use HKCU\\key or HKLM\\key.".into()),
    };
    if path
        .split('\\')
        .any(|part| part.trim().is_empty() || matches!(part, "." | "..") || part.contains('\0'))
        || name.contains('\0')
    {
        return Err("Use HKCU\\key or HKLM\\key without empty or relative components.".into());
    }
    if writing {
        let path = path.to_ascii_lowercase();
        if [
            r"software\policies",
            r"software\microsoft\windows\currentversion\policies",
        ]
        .iter()
        .any(|blocked| {
            path == *blocked
                || path
                    .strip_prefix(blocked)
                    .is_some_and(|suffix| suffix.starts_with('\\'))
        }) {
            return Err("Policy registry keys cannot be changed.".into());
        }
    }
    Ok((root, path))
}

fn query(key: Key, name: &str) -> ToolResult {
    let name = HSTRING::from(name);
    let mut length = 0u32;
    let status = unsafe { RegQueryValueExW(key.0, &name, None, None, None, Some(&mut length)) };
    if missing(status) {
        return Ok("null".into());
    }
    status.ok().map_err(error)?;
    for _ in 0..3 {
        if length > 1024 * 1024 {
            return Err("Registry value exceeds 1 MB.".into());
        }
        let mut bytes = vec![0u8; length as usize];
        let mut kind = REG_VALUE_TYPE::default();
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                &name,
                None,
                Some(&mut kind),
                Some(bytes.as_mut_ptr()),
                Some(&mut length),
            )
        };
        match status {
            ERROR_SUCCESS => return decode(kind, &bytes[..length as usize]),
            ERROR_MORE_DATA => {}
            status if missing(status) => return Ok("null".into()),
            status => return Err(error(status.to_hresult())),
        }
    }
    Err("Registry value changed while it was read.".into())
}

pub(super) fn current(target: &str) -> Result<Option<String>, String> {
    let [path, name]: [String; 2] = serde_json::from_str(target).map_err(error)?;
    let value = read(ReadArgs { path, name })?;
    Ok((value != "null").then_some(value))
}

pub(super) fn restore(target: &str, snapshot: Option<&str>) -> Result<(), String> {
    let [path, name]: [String; 2] = serde_json::from_str(target).map_err(error)?;
    let (root, path) = validate(&path, &name, true)?;
    let path = HSTRING::from(path);
    let name = HSTRING::from(name);
    let mut handle = HKEY::default();
    let Some(snapshot) = snapshot else {
        let status = unsafe { RegOpenKeyExW(root, &path, None, KEY_SET_VALUE, &mut handle) };
        if missing(status) {
            return Ok(());
        }
        status.ok().map_err(error)?;
        let key = Key(handle);
        let status = unsafe { RegDeleteValueW(key.0, &name) };
        return if missing(status) {
            Ok(())
        } else {
            status.ok().map_err(error)
        };
    };
    let snapshot: Value = serde_json::from_str(snapshot).map_err(error)?;
    let value = &snapshot["Value"];
    let text = |value: &Value| -> Result<Vec<u8>, String> {
        let value = value
            .as_str()
            .filter(|text| !text.contains('\0'))
            .ok_or("Expected a string without nulls.")?;
        Ok(value
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect())
    };
    let (kind, bytes) = match snapshot["Type"].as_str() {
        Some("REG_SZ") => (REG_SZ, text(value)?),
        Some("REG_EXPAND_SZ") => (REG_EXPAND_SZ, text(value)?),
        Some("REG_DWORD") => (
            REG_DWORD,
            value
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or("Expected a signed 32-bit number.")?
                .to_le_bytes()
                .to_vec(),
        ),
        Some("REG_QWORD") => (
            REG_QWORD,
            value
                .as_i64()
                .ok_or("Expected a signed 64-bit number.")?
                .to_le_bytes()
                .to_vec(),
        ),
        Some("REG_MULTI_SZ") => {
            let mut bytes = Vec::new();
            for item in value.as_array().ok_or("Expected an array of strings.")? {
                if item.as_str() == Some("") {
                    return Err("Multi-string entries cannot be empty.".into());
                }
                bytes.extend(text(item)?);
            }
            bytes.extend([0, 0]);
            (REG_MULTI_SZ, bytes)
        }
        Some("REG_BINARY" | "REG_NONE") => {
            let kind = if snapshot["Type"] == "REG_BINARY" {
                REG_BINARY
            } else {
                REG_NONE
            };
            (
                kind,
                STANDARD
                    .decode(value.as_str().ok_or("Expected base64 bytes.")?)
                    .map_err(error)?,
            )
        }
        _ => return Err("Unsupported registry value type.".into()),
    };
    if bytes.len() > 1024 * 1024 {
        return Err("Registry value exceeds 1 MB.".into());
    }
    unsafe {
        RegCreateKeyExW(
            root,
            &path,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut handle,
            None,
        )
    }
    .ok()
    .map_err(error)?;
    let key = Key(handle);
    unsafe { RegSetValueExW(key.0, &name, None, kind, Some(&bytes)) }
        .ok()
        .map_err(error)
}

pub(super) fn value_at(path: &str, name: &str) -> Result<Value, String> {
    let result = read(ReadArgs {
        path: path.into(),
        name: name.into(),
    })?;
    Ok(serde_json::from_str::<Value>(&result).map_err(error)?["Value"].take())
}

fn decode(kind: REG_VALUE_TYPE, bytes: &[u8]) -> ToolResult {
    let utf16 = || {
        let (units, tail) = bytes.as_chunks::<2>();
        if !tail.is_empty() {
            return Err("Invalid registry UTF-16 data.");
        }
        let units: Vec<_> = units.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
        Ok(String::from_utf16_lossy(&units))
    };
    let (name, value) = match kind {
        REG_SZ => ("REG_SZ", json!(utf16()?.trim_end_matches('\0'))),
        REG_EXPAND_SZ => ("REG_EXPAND_SZ", json!(utf16()?.trim_end_matches('\0'))),
        REG_MULTI_SZ => (
            "REG_MULTI_SZ",
            json!(
                utf16()?
                    .trim_end_matches('\0')
                    .split_terminator('\0')
                    .collect::<Vec<_>>()
            ),
        ),
        REG_DWORD => (
            "REG_DWORD",
            json!(i32::from_le_bytes(bytes.try_into().map_err(error)?)),
        ),
        REG_QWORD => (
            "REG_QWORD",
            json!(i64::from_le_bytes(bytes.try_into().map_err(error)?)),
        ),
        REG_BINARY => ("REG_BINARY", json!(STANDARD.encode(bytes))),
        REG_NONE => ("REG_NONE", Value::String(STANDARD.encode(bytes))),
        _ => return Err("Unsupported registry value type.".into()),
    };
    json_result(json!({"Type": name, "Value": value}))
}
