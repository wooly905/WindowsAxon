use octopus_tools::TerminalBuffer;
use serde::Serialize;
use std::{env, path::PathBuf, process::Stdio, sync::Mutex};
use tauri::{State, ipc::Channel};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
};

pub struct Terminal(Mutex<Option<Shell>>, TerminalBuffer);

struct Shell {
    input: mpsc::Sender<String>,
    stop: oneshot::Sender<()>,
    task: tauri::async_runtime::JoinHandle<()>,
}

impl Terminal {
    pub fn new(buffer: TerminalBuffer) -> Self {
        Self(Mutex::new(None), buffer)
    }

    pub async fn shutdown(&self) {
        let shell = self.0.lock().unwrap().take();
        if let Some(shell) = shell {
            let _ = shell.stop.send(());
            let _ = shell.task.await;
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalEvent {
    Output { text: String },
    Exit { text: String },
}

#[tauri::command]
pub async fn terminal_start(
    terminal: State<'_, Terminal>,
    events: Channel<TerminalEvent>,
) -> Result<(), String> {
    let mut current = terminal.0.lock().unwrap();
    if current
        .as_ref()
        .is_some_and(|shell| !shell.input.is_closed())
    {
        return Err("PowerShell is already running.".into());
    }
    let system = env::var_os("SystemRoot").ok_or("SystemRoot is missing.")?;
    let powershell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let (input, commands) = mpsc::channel(8);
    let (stop, cancel) = oneshot::channel();
    let child = Command::new(powershell)
        .args(["-NoLogo", "-NoProfile", "-Command", "-"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let task =
        tauri::async_runtime::spawn(forward(child, events, commands, cancel, terminal.1.clone()));
    *current = Some(Shell { input, stop, task });
    Ok(())
}

async fn forward(
    mut child: Child,
    events: Channel<TerminalEvent>,
    mut commands: mpsc::Receiver<String>,
    mut cancel: oneshot::Receiver<()>,
    buffer: TerminalBuffer,
) {
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let session = async {
        stdin.write_all(b"[Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new()\n").await?;
        let input = async {
            while let Some(line) = commands.recv().await {
                buffer.append(&format!("> {line}"));
                stdin.write_all(line.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let output = async {
            let mut out_open = true;
            let mut err_open = true;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            while out_open || err_open {
                let (read, bytes, open) = tokio::select! {
                    read = stdout.read_until(b'\n', &mut out), if out_open => (read?, &mut out, &mut out_open),
                    read = stderr.read_until(b'\n', &mut err), if err_open => (read?, &mut err, &mut err_open),
                };
                *open = read != 0;
                if !bytes.is_empty() {
                    let text = String::from_utf8_lossy(bytes).into_owned();
                    buffer.append(&text);
                    events
                        .send(TerminalEvent::Output { text })
                        .map_err(std::io::Error::other)?;
                    bytes.clear();
                }
            }
            child.wait().await
        };
        tokio::select! {
            status = output => status.map(|status| status.to_string()),
            result = input => result.map(|()| String::from("Input closed.")),
        }
    };
    let text = tokio::select! {
        _ = &mut cancel => "PowerShell stopped.".into(),
        result = session => result.unwrap_or_else(|error| error.to_string()),
    };
    commands.close();
    let _ = child.kill().await;
    let _ = events.send(TerminalEvent::Exit { text });
}

#[tauri::command]
pub fn terminal_send(terminal: State<'_, Terminal>, line: String) -> Result<(), String> {
    let current = terminal.0.lock().unwrap();
    let shell = current.as_ref().ok_or("Start PowerShell first.")?;
    shell
        .input
        .try_send(line)
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn terminal_stop(terminal: State<'_, Terminal>) -> Result<(), String> {
    terminal.shutdown().await;
    Ok(())
}
