use super::{
    execution::{self, Output},
    schedule::{check_powershell_policy, powershell_program},
};
use crate::error;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    os::windows::{ffi::OsStringExt, fs::MetadataExt, io::AsRawHandle},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, ServerOptions},
    process::Command,
    time::{Instant, sleep, timeout},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0},
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::{
            Com::CoTaskMemFree,
            Pipes::GetNamedPipeClientProcessId,
            Threading::{GetCurrentProcess, GetProcessId, OpenProcessToken, WaitForSingleObject},
        },
        UI::{
            Shell::{
                FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG, SEE_MASK_NOASYNC,
                SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

const PIPE: &str = r"\\.\pipe\WindowsAxon.Elevated.";
const MAX_CODE: u64 = 512 * 1024;
const MAX_RESULT: u64 = 12 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Reply {
    code: i32,
    out: String,
    err: String,
}

struct Process(usize);
impl Process {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.handle()) };
    }
}

pub(super) async fn launch(script: &Path, hash: &str, limit: Duration) -> Result<Output, String> {
    let exe = std::env::current_exe()
        .map_err(error)?
        .with_file_name("octopus-elevated.exe");
    if !exe.is_file() {
        return Err("The Rust elevated script host is not installed.".into());
    }
    let name = format!("{PIPE}{}", uuid::Uuid::new_v4().simple());
    let mut pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&name)
        .map_err(error)?;
    let script = script
        .to_str()
        .filter(|path| !path.contains('"'))
        .ok_or("Invalid script path.")?;
    let arguments = format!("\"{script}\" {hash} \"{name}\" {}", limit.as_secs());
    let process = tokio::task::spawn_blocking(move || start(&exe, &arguments))
        .await
        .map_err(error)??;
    let expected = unsafe { GetProcessId(process.handle()) };
    let connect_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        tokio::select! {
            connected = pipe.connect() => {
                connected.map_err(error)?;
                let mut id = 0;
                unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut id) }.map_err(error)?;
                if id == expected && expected != 0 { break; }
                pipe.disconnect().map_err(error)?;
            }
            _ = sleep(Duration::from_millis(100)) => {
                if Instant::now() >= connect_deadline
                    || unsafe { WaitForSingleObject(process.handle(), 0) } == WAIT_OBJECT_0
                {
                    return Err("The elevated host exited without connecting.".into());
                }
            }
        }
    }
    let mut bytes = Vec::new();
    timeout(
        limit + Duration::from_secs(5),
        (&mut pipe).take(MAX_RESULT + 1).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| "The elevated operation timed out.")?
    .map_err(error)?;
    if bytes.len() as u64 > MAX_RESULT {
        return Err("The elevated result was too large.".into());
    }
    let reply: Reply = serde_json::from_slice(&bytes).map_err(error)?;
    Ok(Output {
        exit_code: reply.code,
        stdout: reply.out,
        stderr: reply.err,
    })
}

fn start(exe: &Path, arguments: &str) -> Result<Process, String> {
    let file = HSTRING::from(exe.as_os_str());
    let args = HSTRING::from(arguments);
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: HWND::default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut launch) }.map_err(error)?;
    if launch.hProcess.is_invalid() {
        return Err("Windows did not return an elevated process handle.".into());
    }
    Ok(Process(launch.hProcess.0 as usize))
}

fn elevated() -> Result<bool, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(error)?;
    let token = Process(token.0 as usize);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    unsafe {
        GetTokenInformation(
            token.handle(),
            TokenElevation,
            Some(std::ptr::from_mut(&mut elevation).cast()),
            std::mem::size_of_val(&elevation) as u32,
            &mut size,
        )
    }
    .map_err(error)?;
    Ok(elevation.TokenIsElevated != 0)
}

#[doc(hidden)]
pub async fn serve(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let (script, hash, pipe, limit) = parse(args)?;
    if !elevated()? {
        return Err("The helper must be launched through Windows elevation.".into());
    }
    let mut channel = ClientOptions::new().open(&pipe).map_err(error)?;
    let result = tokio::select! {
        _ = channel.read_u8() => return Err("The launcher disconnected.".into()),
        result = execute(&script, &hash, limit) => result,
    };
    let reply = match result {
        Ok(output) => Reply {
            code: output.exit_code,
            out: output.stdout,
            err: output.stderr,
        },
        Err(err) => Reply {
            code: 1,
            out: String::new(),
            err,
        },
    };
    channel
        .write_all(&serde_json::to_vec(&reply).map_err(error)?)
        .await
        .map_err(error)?;
    Ok(())
}

fn parse(
    args: impl Iterator<Item = OsString>,
) -> Result<(PathBuf, String, String, Duration), String> {
    let [script, hash, pipe, limit]: [OsString; 4] = args
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "Invalid elevated helper arguments.")?;
    let script = PathBuf::from(script);
    if !script.is_absolute()
        || !matches!(
            script.extension().and_then(|ext| ext.to_str()),
            Some("ps1" | "py")
        )
        || script.as_os_str().to_string_lossy().starts_with(r"\\")
    {
        return Err("The approved script must be a local PowerShell or Python file.".into());
    }
    let hash = hash.into_string().map_err(|_| "Invalid script checksum.")?;
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Invalid script checksum.".into());
    }
    let pipe = pipe.into_string().map_err(|_| "Invalid pipe.")?;
    if pipe
        .strip_prefix(PIPE)
        .is_none_or(|name| name.len() != 32 || uuid::Uuid::parse_str(name).is_err())
    {
        return Err("Invalid pipe.".into());
    }
    let limit = limit
        .to_str()
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| (1..=3600).contains(n))
        .ok_or("Invalid elevated timeout.")?;
    Ok((script, hash, pipe, Duration::from_secs(limit)))
}

async fn execute(script: &Path, hash: &str, limit: Duration) -> Result<Output, String> {
    let file = tokio::fs::File::open(script).await.map_err(error)?;
    if !file.metadata().await.map_err(error)?.is_file() {
        return Err("Invalid script file.".into());
    }
    let mut code = Vec::new();
    file.take(MAX_CODE + 1)
        .read_to_end(&mut code)
        .await
        .map_err(error)?;
    if code.len() as u64 > MAX_CODE
        || !hash.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(&code)))
    {
        return Err("The script does not match its approved SHA-256.".into());
    }
    let system = super::execution::system_program("")?;
    let (mut command, bytes) = if script.extension().and_then(|ext| ext.to_str()) == Some("py") {
        let mut command = Command::new(system_python()?);
        command.args(["-I", "-S", "-X", "utf8", "-"]);
        (command, code)
    } else {
        check_powershell_policy()?;
        let encoded = STANDARD.encode(code);
        let input = format!(
            "[Console]::OutputEncoding=[Text.UTF8Encoding]::new()\n$ErrorActionPreference='Stop'\ntry {{ & ([scriptblock]::Create([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))) }} catch {{ [Console]::Error.WriteLine($_); exit 1 }}\n\n"
        );
        let powershell = powershell_program()?;
        let modules = powershell
            .parent()
            .ok_or("Windows PowerShell path is invalid.")?
            .join("Modules");
        let mut command = Command::new(powershell);
        command
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "-"])
            .env("PSModulePath", modules);
        (command, input.into_bytes())
    };
    command.current_dir(&system).env("PATH", &system);
    execution::run(command, Some(&bytes), limit, false).await
}

fn system_python() -> Result<PathBuf, String> {
    let root = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None)
            .map_err(error)?;
        let root = PathBuf::from(OsString::from_wide(folder.as_wide()));
        CoTaskMemFree(Some(folder.0.cast()));
        root
    };
    let mut match_found = None;
    for item in std::fs::read_dir(root)
        .map_err(error)?
        .filter_map(Result::ok)
    {
        let name = item.file_name();
        let Some(version) = name
            .to_str()
            .and_then(|name| name.strip_prefix("Python3"))
            .and_then(|suffix| suffix.parse::<u16>().ok())
            .filter(|version| (11..=99).contains(version))
        else {
            continue;
        };
        let path = item.path().join("python.exe");
        if match_found
            .as_ref()
            .is_none_or(|(current, _)| version > *current)
            && std::fs::symlink_metadata(item.path())
                .is_ok_and(|meta| meta.is_dir() && meta.file_attributes() & 0x400 == 0)
            && std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.file_attributes() & 0x400 == 0)
        {
            match_found = Some((version, path));
        }
    }
    match_found.map(|(_, path)| path).ok_or_else(|| "Elevated Python requires Python 3.11 or later installed for all users in Program Files.".into())
}

#[cfg(test)]
mod tests {
    use super::{PIPE, parse};

    #[test]
    fn elevated_requests_require_a_local_script_a_sha256_and_a_private_pipe_name() {
        let pipe = format!("{PIPE}{}", uuid::Uuid::new_v4().simple());
        let digest = "f".repeat(64);
        assert!(
            parse(
                [r"C:\users\test\reviewed.ps1", &digest, &pipe, "120"]
                    .map(Into::into)
                    .into_iter()
            )
            .is_ok()
        );
        assert!(
            parse(
                [r"\\server\share\reviewed.ps1", &digest, &pipe, "120"]
                    .map(Into::into)
                    .into_iter()
            )
            .is_err()
        );
        assert!(
            parse(
                [
                    r"C:\users\test\reviewed.ps1",
                    &digest,
                    r"\\.\pipe\other",
                    "120"
                ]
                .map(Into::into)
                .into_iter()
            )
            .is_err()
        );
    }
}
