use super::{schedule, settings::windows_path};
use crate::{DANGER, READ, ToolResult, ToolSet, error, json_result};
use base64::{Engine, engine::general_purpose::STANDARD};
use octopus_core::approval::ToolRisk;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        SystemInformation::GetSystemDirectoryW,
        Threading::CREATE_NO_WINDOW,
    },
};

const CAPTURE: usize = 1024 * 1024;

#[derive(Clone, Default)]
pub struct TerminalBuffer(Arc<Mutex<VecDeque<String>>>);

impl TerminalBuffer {
    pub fn append(&self, text: &str) {
        let mut lines = self.0.lock().unwrap();
        for line in text.lines() {
            if lines.len() == 1000 {
                lines.pop_front();
            }
            lines.push_back(line.chars().take(8192).collect());
        }
    }

    fn read(&self, lines: usize) -> String {
        let buffer = self.0.lock().unwrap();
        if buffer.is_empty() {
            return "The terminal buffer is empty.".into();
        }
        buffer
            .iter()
            .skip(buffer.len().saturating_sub(lines.clamp(1, 1000)))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Run {
    command: String,
    working_directory: Option<PathBuf>,
}

#[derive(Deserialize, JsonSchema)]
struct Read {
    lines: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct WingetSearch {
    query: String,
}

#[derive(Deserialize, JsonSchema)]
struct WingetInstall {
    id: String,
}

pub(super) fn register(set: &mut ToolSet, buffer: TerminalBuffer) {
    let log = buffer.clone();
    set.add("command_run", "Run one non-elevated Windows command using cmd.exe. Returns exit code, stdout, and stderr.",
        DANGER, move |args: Run| {
            let buffer = buffer.clone();
            async move { command(args, buffer).await }
        });
    set.sync(
        "terminal_read",
        "Read recent output and commands from the WindowsAxon terminal.",
        ToolRisk {
            policy_driven: true,
            ..READ
        },
        move |args: Read| Ok(log.read(args.lines.unwrap_or(100))),
    );
    set.add(
        "winget_search",
        "Search the winget catalog without installing a package.",
        READ,
        |args: WingetSearch| async move {
            if args.query.trim().is_empty() || args.query.starts_with('-') {
                return Err("Enter a package search query.".into());
            }
            let mut child = Command::new(winget()?);
            child.args([
                "search",
                "--query",
                args.query.trim(),
                "--source",
                "winget",
                "--accept-source-agreements",
                "--disable-interactivity",
            ]);
            checked(child, Duration::from_secs(60)).await
        },
    );
    set.add(
        "winget_install",
        "Install an exact winget package ID for the current user after approval.",
        DANGER,
        |args: WingetInstall| async move { install(&args.id).await },
    );
}

fn winget() -> Result<PathBuf, String> {
    let app_data = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing.")?;
    let path = PathBuf::from(app_data).join(r"Microsoft\WindowsApps\winget.exe");
    if !path.exists() {
        return Err("winget is unavailable. Install Windows App Installer.".into());
    }
    Ok(path)
}

pub(super) async fn install(id: &str) -> ToolResult {
    if id.is_empty()
        || id.len() > 160
        || id.starts_with(['-', '.'])
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
    {
        return Err("Enter an exact winget package ID.".into());
    }
    let mut child = Command::new(winget()?);
    child.args([
        "install",
        "--id",
        id,
        "--exact",
        "--source",
        "winget",
        "--scope",
        "user",
        "--silent",
        "--accept-package-agreements",
        "--accept-source-agreements",
        "--disable-interactivity",
    ]);
    checked(child, Duration::from_secs(300)).await
}

async fn command(args: Run, buffer: TerminalBuffer) -> ToolResult {
    let command = args.command.trim();
    if command.is_empty() || command.contains(['\r', '\n', '\0']) {
        return Err("Enter a single Windows command line.".into());
    }
    let lower = command.to_ascii_lowercase();
    if lower.contains("powershell") || lower.contains("pwsh") {
        schedule::check_powershell_policy()?;
    }
    let cwd = match args.working_directory {
        Some(path) if path.is_absolute() && path.is_dir() => path,
        Some(_) => return Err("workingDirectory must be an existing absolute folder.".into()),
        None => std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or(std::env::current_dir().map_err(error)?),
    };
    let mut child = Command::new(system_program("cmd.exe")?);
    child
        .current_dir(&cwd)
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"{command}\""));
    buffer.append(&format!("[Axon] {}> {command}", cwd.display()));
    let result = run(child, None, Duration::from_secs(120), false).await?;
    buffer.append(&result.stdout);
    buffer.append(&result.stderr);
    json_result(
        json!({"exitCode": result.exit_code, "stdout": result.stdout, "stderr": result.stderr}),
    )
}

pub(super) fn system_program(name: impl AsRef<Path>) -> Result<PathBuf, String> {
    let system = windows_path(|buffer| unsafe { GetSystemDirectoryW(Some(buffer)) })?;
    Ok(system.join(name))
}

pub(super) async fn checked(command: Command, limit: Duration) -> ToolResult {
    let output = run(command, None, limit, false).await?;
    if output.exit_code == 0 {
        Ok(output.stdout)
    } else {
        Err(format!(
            "Exit code {}. {}\n{}",
            output.exit_code, output.stdout, output.stderr
        ))
    }
}

pub(super) fn ps_script(script: &str, args: serde_json::Value) -> Result<Command, String> {
    schedule::check_powershell_policy()?;
    let json = STANDARD.encode(args.to_string());
    let script = format!(
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new(); $ErrorActionPreference='Stop'; $p=ConvertFrom-Json ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{json}')));\n{script}"
    );
    let mut child = Command::new(schedule::powershell_program()?);
    child.args([
        "-NoProfile",
        "-NonInteractive",
        "-EncodedCommand",
        &ps_encode(&script),
    ]);
    Ok(child)
}

pub(super) fn ps_encode(script: &str) -> String {
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

pub(in crate::windows) struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

struct Job(HANDLE);

// The handle stays valid until the owning job is dropped, and Windows job handles can cross threads.
unsafe impl Send for Job {}

impl Job {
    fn new(child: &Child) -> Result<Self, String> {
        let job = Self(unsafe { CreateJobObjectW(None, None) }.map_err(error)?);
        job.kill_on_close(true)?;
        let process = child
            .raw_handle()
            .ok_or("The child process is unavailable.")?;
        unsafe { AssignProcessToJobObject(job.0, HANDLE(process)) }.map_err(error)?;
        Ok(job)
    }

    fn kill_on_close(&self, active: bool) -> Result<(), String> {
        let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if active {
            limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        unsafe {
            SetInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limit).cast(),
                std::mem::size_of_val(&limit) as u32,
            )
        }
        .map_err(error)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(in crate::windows) async fn run(
    mut command: Command,
    input: Option<&[u8]>,
    limit: Duration,
    preserve: bool,
) -> Result<Output, String> {
    command
        .creation_flags(CREATE_NO_WINDOW.0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = command.spawn().map_err(error)?;
    let job = Job::new(&child)?;
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let capture = timeout(limit, async {
        let write = async {
            if let (Some(mut stdin), Some(bytes)) = (stdin.take(), input) {
                stdin.write_all(bytes).await?;
            }
            Ok(())
        };
        let (status, stdout, stderr, ()) =
            tokio::try_join!(child.wait(), drain(stdout), drain(stderr), write)?;
        Ok::<_, std::io::Error>((status, stdout, stderr))
    })
    .await
    .map_err(|_| "The process timed out.".to_owned())?
    .map_err(error)?;
    if preserve && capture.0.success() {
        job.kill_on_close(false)?;
    }
    Ok(Output {
        exit_code: capture.0.code().unwrap_or(-1),
        stdout: capture.1,
        stderr: capture.2,
    })
}

async fn drain(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut text = Vec::new();
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        let read = pipe.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let keep = read.min(CAPTURE.saturating_sub(text.len()));
        text.extend(&buffer[..keep]);
        truncated |= keep < read;
    }
    let mut text = String::from_utf8_lossy(&text).into_owned();
    if truncated {
        text.push_str("\n[output truncated]");
    }
    Ok(text)
}
