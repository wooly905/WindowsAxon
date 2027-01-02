use crate::{CHANGE, NoArgs, READ, ToolResult, ToolSet, error, json_result};
use octopus_core::approval::{ApprovalRule, Decision, ToolCall};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::File,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HLOCAL, HWND, LocalFree},
        Media::Audio::{
            Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia,
            eRender,
        },
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, LookupAccountSidW,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE,
        },
        Storage::FileSystem::{
            CopyFileW, FILE_NAME_NORMALIZED, GetDiskFreeSpaceExW, GetDriveTypeW,
            GetFinalPathNameByHandleW, GetLogicalDrives, MOVE_FILE_FLAGS, MOVEFILE_COPY_ALLOWED,
            MoveFileExW,
        },
        System::{
            Com::{
                CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT, COINIT_APARTMENTTHREADED,
                COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize, STGM_READ,
                StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            },
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
                OpenClipboard, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
            WindowsProgramming::DRIVE_FIXED,
        },
        UI::{
            Shell::{
                FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOFX_EARLYFAILURE,
                FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IShellItem,
                SHCreateItemFromParsingName,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
            },
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

mod access;
mod browser;
mod desktop;
pub mod elevated;
mod execution;
mod launch;
mod management;
pub(super) use browser::BrowserRule;
mod network;
mod registry;
mod schedule;
mod settings;
mod undo;
mod updates;
pub use execution::TerminalBuffer;
pub use schedule::ScheduledScripts;
pub(super) use schedule::{ScheduleRule, ScriptAuthor};
pub use schedule::{TaskAlerts, task_alerts};
pub(super) use updates::MaintenanceApproval;

pub(super) fn register(
    set: &mut ToolSet,
    data_folder: Option<PathBuf>,
    allowed_private_hosts: &[String],
    terminal: TerminalBuffer,
    skills: Option<PathBuf>,
) {
    let journal = undo::Journal::new(data_folder);
    browser::register(set, journal.clone(), allowed_private_hosts);
    set.script_author = Some(ScriptAuthor::new(journal.clone(), set.scheduled_scripts()));
    set.sync(
        "clipboard_get",
        "Read Unicode text from the clipboard.",
        CHANGE,
        |_: NoArgs| clipboard_get(),
    );
    set.sync(
        "clipboard_set",
        "Replace the clipboard text.",
        CHANGE,
        |args: TextArg| clipboard_set(&args.text),
    );
    set.sync(
        "disk_get_usage",
        "Read total, used and free space on ready drives.",
        READ,
        |_: NoArgs| disks(),
    );
    set.sync(
        "system_get_info",
        "Read the operating system, processor and computer information.",
        READ,
        |_: NoArgs| system_info(),
    );
    set.sync(
        "system_get_performance",
        "Read CPU and memory usage and the top five processes.",
        READ,
        |_: NoArgs| performance(),
    );
    set.sync(
        "process_list",
        "List up to 50 processes, optionally filtered by name.",
        READ,
        |args: NameArg| processes(&args.name),
    );
    set.sync(
        "service_list",
        "Read up to 50 service names, states and start modes.",
        READ,
        |args: NameArg| services(&args.name),
    );
    set.sync(
        "printer_list",
        "Read printer names, states, ports, drivers, and default status.",
        READ,
        |_: NoArgs| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let conn = wmi::WMIConnection::new().map_err(error)?;
            json_result(wmi(
                &conn,
                "SELECT Name,PrinterStatus,Default,PortName,DriverName FROM Win32_Printer",
            )?)
        },
    );
    set.sync(
        "print_queue_list",
        "List print jobs for the named printer.",
        READ,
        |args: PrinterArg| {
            let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
            let conn = wmi::WMIConnection::new().map_err(error)?;
            let prefix = format!("{},", args.printer.to_lowercase());
            let jobs = wmi(
                &conn,
                "SELECT Name,JobId,Owner,Document,Status FROM Win32_PrintJob",
            )?;
            json_result(
                jobs.into_iter()
                    .filter(|job| {
                        job["Name"]
                            .as_str()
                            .is_some_and(|name| name.to_lowercase().starts_with(&prefix))
                    })
                    .collect::<Vec<_>>(),
            )
        },
    );
    set.sync(
        "volume_get",
        "Read default audio output device, level, and mute state.",
        READ,
        |_: NoArgs| volume(),
    );
    access::register(set, journal.clone(), skills.clone());
    desktop::register(set, skills);
    execution::register(set, terminal);
    launch::register(set);
    management::register(set);
    updates::register(set, journal.clone());
    network::register(set);
    registry::register(set, journal.clone());
    settings::register(set, journal.clone());
    schedule::register(set, journal.clone(), set.scheduled_scripts());
    undo::register(set, journal);
}

#[derive(Deserialize, JsonSchema)]
struct TextArg {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct NameArg {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct PrinterArg {
    printer: String,
}

pub(super) struct ClipboardRule;

impl ApprovalRule for ClipboardRule {
    fn applies_to(&self, name: &str) -> bool {
        name == "clipboard_get"
    }
    fn decide(&self, _: &ToolCall) -> Decision {
        Decision {
            note: Some("Clipboard text may contain sensitive information and will be sent to the configured model.".into()),
            ..Decision::ASK
        }
    }
    fn always_asks(&self, _: &ToolCall) -> bool {
        true
    }
}

struct Apartment;

impl Apartment {
    fn enter(mode: COINIT) -> Result<Self, String> {
        unsafe { CoInitializeEx(None, mode).ok() }.map_err(error)?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn wide(path: &Path) -> Result<Vec<u16>, String> {
    let units = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if units.contains(&0) {
        return Err("Path contains a NUL character.".into());
    }
    Ok(units.into_iter().chain([0]).collect())
}

pub(super) fn file_path(file: &File) -> Result<PathBuf, String> {
    let mut buffer = vec![0; 512];
    let handle = HANDLE(file.as_raw_handle());
    loop {
        let written =
            unsafe { GetFinalPathNameByHandleW(handle, &mut buffer, FILE_NAME_NORMALIZED) }
                as usize;
        if written == 0 {
            return Err(error(windows::core::Error::from_thread()));
        }
        if written < buffer.len() {
            return Ok(OsString::from_wide(&buffer[..written]).into());
        }
        buffer.resize(written + 1, 0);
    }
}

pub(super) fn file_copy(source: &Path, destination: &Path) -> Result<(), String> {
    let source = wide(source)?;
    let destination = wide(destination)?;
    unsafe { CopyFileW(PCWSTR(source.as_ptr()), PCWSTR(destination.as_ptr()), true) }.map_err(error)
}

pub(super) fn acl(path: &Path) -> ToolResult {
    let path = wide(path)?;
    let flags = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    unsafe {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            flags,
            Some(&mut owner),
            None,
            None,
            None,
            &mut descriptor,
        )
        .ok()
        .map_err(error)?;
        let mut sddl = PWSTR::null();
        let result = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            flags,
            &mut sddl,
            None,
        )
        .map_err(error)
        .and_then(|_| {
            let rules = sddl.to_string().map_err(error);
            let _ = LocalFree(Some(HLOCAL(sddl.0.cast())));
            rules
        });
        let name = account_name(owner);
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        let rules = result?;
        Ok(match name {
            Some(name) => format!("Owner: {name}\n{rules}"),
            None => rules,
        })
    }
}

fn account_name(owner: PSID) -> Option<String> {
    if owner.is_invalid() {
        return None;
    }
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut name_length, mut domain_length) = (name.len() as u32, domain.len() as u32);
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            owner,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_length,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_length,
            &mut SID_NAME_USE::default(),
        )
        .ok()?;
    }
    let name = String::from_utf16_lossy(&name[..name_length as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_length as usize]);
    Some(if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    })
}

pub(super) fn file_move(source: &Path, destination: &Path) -> Result<(), String> {
    let flags = if source.is_dir() {
        MOVE_FILE_FLAGS(0)
    } else {
        MOVEFILE_COPY_ALLOWED
    };
    let source = wide(source)?;
    let destination = wide(destination)?;
    unsafe { MoveFileExW(PCWSTR(source.as_ptr()), PCWSTR(destination.as_ptr()), flags) }
        .map_err(error)
}

pub(super) fn recycle(path: &Path) -> Result<(), String> {
    let root = path.ancestors().last().ok_or("Missing drive root.")?;
    let prefix = path.components().next();
    if !matches!(prefix, Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Err("Only local fixed-drive items can be recycled.".into());
    }
    let root = wide(root)?;
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
        return Err("Only local fixed-drive items can be recycled.".into());
    }
    let _apartment = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    let path_wide = wide(path)?;
    unsafe {
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        let item: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(path_wide.as_ptr()), None).map_err(error)?;
        operation
            .SetOperationFlags(
                FOFX_RECYCLEONDELETE
                    | FOFX_EARLYFAILURE
                    | FOF_NOERRORUI
                    | FOF_SILENT
                    | FOF_NOCONFIRMATION,
            )
            .map_err(error)?;
        operation.DeleteItem(&item, None).map_err(error)?;
        operation.PerformOperations().map_err(error)?;
        if operation
            .GetAnyOperationsAborted()
            .map_err(error)?
            .as_bool()
            || path.symlink_metadata().is_ok()
        {
            return Err("The item was not recycled.".into());
        }
    }
    Ok(())
}

const TEXT_FORMAT: u32 = CF_UNICODETEXT.0 as u32;

struct Clipboard(HWND);

impl Clipboard {
    fn open() -> Result<Self, String> {
        unsafe {
            let owner = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .map_err(error)?;
            for attempt in 0..10 {
                if OpenClipboard(Some(owner)).is_ok() {
                    return Ok(Self(owner));
                }
                if attempt < 9 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            let _ = DestroyWindow(owner);
        }
        Err("The clipboard is in use by another application. Try again.".into())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
            let _ = DestroyWindow(self.0);
        }
    }
}

fn clipboard_get() -> ToolResult {
    let _apartment = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    unsafe {
        let _clipboard = Clipboard::open()?;
        if IsClipboardFormatAvailable(TEXT_FORMAT).is_err() {
            return Ok("No text on the clipboard.".into());
        }
        let handle = HGLOBAL(GetClipboardData(TEXT_FORMAT).map_err(error)?.0);
        let units = (GlobalSize(handle) / 2).min(32_768);
        let pointer = GlobalLock(handle).cast::<u16>();
        if pointer.is_null() {
            return Err(error(windows::core::Error::from_thread()));
        }
        let data = std::slice::from_raw_parts(pointer, units);
        let text = clipboard_text(data);
        let _ = GlobalUnlock(handle);
        Ok(text)
    }
}

fn clipboard_text(data: &[u16]) -> String {
    let end = data
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(data.len());
    String::from_utf16_lossy(&data[..end])
}

fn clipboard_units(text: &str) -> Result<Vec<u16>, String> {
    if text.contains('\0') {
        return Err("Clipboard text cannot contain a NUL character.".into());
    }
    let units: Vec<_> = text.encode_utf16().chain([0]).collect();
    if units.len() > 32_768 {
        return Err("Clipboard text exceeds 32767 characters.".into());
    }
    Ok(units)
}

fn clipboard_set(text: &str) -> ToolResult {
    let units = clipboard_units(text)?;
    let _apartment = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    unsafe {
        let _clipboard = Clipboard::open()?;
        let handle = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2).map_err(error)?;
        let result = (|| {
            let pointer = GlobalLock(handle).cast::<u16>();
            if pointer.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
            let _ = GlobalUnlock(handle);
            EmptyClipboard()?;
            SetClipboardData(TEXT_FORMAT, Some(HANDLE(handle.0)))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = GlobalFree(Some(handle));
        }
        result.map_err(error)?;
    }
    Ok("Clipboard text updated.".into())
}

fn disks() -> ToolResult {
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(error(windows::core::Error::from_thread()));
    }
    let mut rows = Vec::new();
    for drive in 0..26 {
        if drives & (1 << drive) == 0 {
            continue;
        }
        let root = format!("{}:\\", char::from(b'A' + drive));
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe {
            GetDiskFreeSpaceExW(
                &HSTRING::from(&root),
                Some(&mut available),
                Some(&mut total),
                Some(&mut free),
            )
        }
        .is_ok()
        {
            rows.push(json!({"Name": root, "TotalSize": total, "Free": available, "Used": total.saturating_sub(free)}));
        }
    }
    json_result(rows)
}

fn wmi(conn: &wmi::WMIConnection, query: &str) -> Result<Vec<Value>, String> {
    let rows: Vec<std::collections::HashMap<String, wmi::Variant>> =
        conn.raw_query(query).map_err(error)?;
    rows.into_iter()
        .map(|row| serde_json::to_value(row).map_err(error))
        .collect()
}

fn system_info() -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let conn = wmi::WMIConnection::new().map_err(error)?;
    json_result(json!({
        "OS": wmi(&conn, "SELECT Caption,Version,LastBootUpTime,TotalVisibleMemorySize FROM Win32_OperatingSystem")?,
        "CPU": wmi(&conn, "SELECT Name,NumberOfCores,NumberOfLogicalProcessors FROM Win32_Processor")?,
        "Computer": wmi(&conn, "SELECT Name,Domain,PartOfDomain,Workgroup,UserName,Manufacturer,Model FROM Win32_ComputerSystem")?
    }))
}

fn performance() -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let conn = wmi::WMIConnection::new().map_err(error)?;
    let processes = wmi(
        &conn,
        "SELECT Name,IDProcess,PercentProcessorTime,WorkingSet FROM Win32_PerfFormattedData_PerfProc_Process WHERE IDProcess<>0",
    )?;
    let top = |field: &str| {
        let mut rows: Vec<_> = processes.iter().collect();
        rows.sort_by_key(|item| {
            std::cmp::Reverse(
                item[field]
                    .as_u64()
                    .or_else(|| item[field].as_str()?.parse().ok())
                    .unwrap_or_default(),
            )
        });
        rows.truncate(5);
        rows
    };
    json_result(json!({
        "CPU": wmi(&conn, "SELECT PercentProcessorTime FROM Win32_PerfFormattedData_PerfOS_Processor WHERE Name='_Total'")?,
        "Memory": wmi(&conn, "SELECT FreePhysicalMemory,TotalVisibleMemorySize FROM Win32_OperatingSystem")?,
        "TopCpu": top("PercentProcessorTime"),
        "TopMemory": top("WorkingSet")
    }))
}

fn filtered(rows: Vec<Value>, needle: &str, fields: &[&str]) -> ToolResult {
    let needle = needle.to_lowercase();
    json_result(
        rows.into_iter()
            .filter(|row| {
                fields.iter().any(|field| {
                    row[field]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&needle)
                })
            })
            .take(50)
            .collect::<Vec<_>>(),
    )
}

fn processes(name: &str) -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let conn = wmi::WMIConnection::new().map_err(error)?;
    filtered(
        wmi(
            &conn,
            "SELECT ProcessId,Name,WorkingSetSize FROM Win32_Process",
        )?,
        name,
        &["Name"],
    )
}

fn services(name: &str) -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    let conn = wmi::WMIConnection::new().map_err(error)?;
    filtered(
        wmi(
            &conn,
            "SELECT Name,DisplayName,State,StartMode FROM Win32_Service",
        )?,
        name,
        &["Name", "DisplayName"],
    )
}

fn volume() -> ToolResult {
    let _apartment = Apartment::enter(COINIT_MULTITHREADED)?;
    unsafe {
        let device = audio_device()?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).map_err(error)?;
        let property = device.OpenPropertyStore(STGM_READ).map_err(error)?;
        let mut value = property
            .GetValue(&PKEY_Device_FriendlyName)
            .map_err(error)?;
        let name = PropVariantToStringAlloc(&value);
        let _ = PropVariantClear(&mut value);
        let name = name.map_err(error)?;
        let friendly_name = name.to_string();
        CoTaskMemFree(Some(name.0.cast()));
        json_result(json!({
            "FriendlyName": friendly_name.map_err(error)?,
            "Level": volume.GetMasterVolumeLevelScalar().map_err(error)? * 100.0,
            "Mute": volume.GetMute().map_err(error)?.as_bool()
        }))
    }
}

fn audio_device() -> Result<windows::Win32::Media::Audio::IMMDevice, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(error)?;
        enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .map_err(error)
    }
}

#[cfg(test)]
#[test]
fn clipboard_unicode_round_trip_stops_at_the_terminator() {
    let text = "WindowsAxon 測試";
    let mut units = clipboard_units(text).unwrap();
    units.push(b'x' as u16);
    assert_eq!(clipboard_text(&units), text);
    assert!(clipboard_units("invalid\0text").is_err());
    assert!(clipboard_units(&"😀".repeat(16_384)).is_err());
}
