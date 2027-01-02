use crate::error;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use uuid::Uuid;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) struct Cdp {
    socket: Socket,
    next_id: u64,
    automatic: HashSet<String>,
    frames: HashMap<String, FrameSession>,
}

struct FrameSession {
    parent: String,
    session: String,
}

impl Cdp {
    async fn connect(endpoint: &str) -> Result<Self, String> {
        let config = WebSocketConfig::default().max_message_size(Some(32 * 1024 * 1024));
        let (socket, _) = tokio::time::timeout(
            Duration::from_secs(3),
            connect_async_with_config(endpoint, Some(config), true),
        )
        .await
        .map_err(error)?
        .map_err(error)?;
        Ok(Self {
            socket,
            next_id: 0,
            automatic: HashSet::new(),
            frames: HashMap::new(),
        })
    }

    pub(super) async fn call(
        &mut self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut request = json!({"id":id,"method":method,"params":params});
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            self.socket
                .send(Message::Text(request.to_string().into()))
                .await
                .map_err(error)?;
            while let Some(message) = self.socket.next().await {
                let Message::Text(message) = message.map_err(error)? else {
                    continue;
                };
                let value: Value = serde_json::from_str(&message).map_err(error)?;
                if value["id"] != id {
                    self.event(&value);
                    continue;
                }
                if !value["error"].is_null() {
                    return Err(format!(
                        "{method}: {}",
                        value["error"]["message"]
                            .as_str()
                            .unwrap_or("CDP command failed.")
                    ));
                }
                return Ok(value["result"].clone());
            }
            Err("The browser disconnected.".into())
        })
        .await
        .map_err(|_| format!("{method} timed out."))?
    }

    fn event(&mut self, event: &Value) {
        let params = &event["params"];
        match event["method"].as_str() {
            Some("Target.attachedToTarget") if params["targetInfo"]["type"] == "iframe" => {
                if let (Some(target), Some(parent), Some(session)) = (
                    params["targetInfo"]["targetId"].as_str(),
                    event["sessionId"].as_str(),
                    params["sessionId"].as_str(),
                ) {
                    self.frames.insert(
                        target.into(),
                        FrameSession {
                            parent: parent.into(),
                            session: session.into(),
                        },
                    );
                }
            }
            Some("Target.detachedFromTarget") => {
                if let Some(session) = params["sessionId"].as_str() {
                    self.automatic.remove(session);
                    self.frames
                        .retain(|_, frame| frame.session != session && frame.parent != session);
                }
            }
            _ => {}
        }
    }

    pub(super) async fn frame_session(
        &mut self,
        parents: &[String],
        frame: &str,
    ) -> Result<String, String> {
        for parent in parents.iter().rev() {
            if self.world(parent, frame).await.is_ok() {
                return Ok(parent.clone());
            }
        }
        let parent = parents.last().ok_or("Missing browser frame parent.")?;
        if !self.automatic.contains(parent) {
            self.call(
                Some(parent),
                "Target.setAutoAttach",
                json!({
                    "autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true,
                    "filter":[{"type":"iframe"},{"exclude":true}]
                }),
            )
            .await?;
            self.automatic.insert(parent.clone());
        }
        for _ in 0..5 {
            self.call(Some(parent), "Page.getFrameTree", json!({}))
                .await?;
            if let Some(session) = self
                .frames
                .get(frame)
                .filter(|session| parents.contains(&session.parent))
                .map(|frame| frame.session.clone())
                && self.world(&session, frame).await.is_ok()
            {
                return Ok(session);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        Err("The browser frame has no verified execution context.".into())
    }

    pub(super) async fn attach(&mut self, target: &str) -> Result<String, String> {
        let response = self
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        id(&response, "sessionId")
    }

    pub(super) async fn evaluate(
        &mut self,
        session: &str,
        frame: &str,
        expression: &str,
        by_value: bool,
    ) -> Result<Value, String> {
        let context = self.world(session, frame).await?;
        let result = self
            .call(
                Some(session),
                "Runtime.evaluate",
                json!({
                    "contextId": context, "expression":expression, "returnByValue":by_value,
                    "awaitPromise":true, "timeout":7500, "silent":true
                }),
            )
            .await?;
        if !result["exceptionDetails"].is_null() {
            return Err(result["result"]["description"]
                .as_str()
                .unwrap_or("The browser could not evaluate the page.")
                .lines()
                .next()
                .unwrap_or_default()
                .into());
        }
        Ok(if by_value {
            result["result"]["value"].clone()
        } else {
            result["result"].clone()
        })
    }

    async fn world(&mut self, session: &str, frame: &str) -> Result<u64, String> {
        let world = self
            .call(
                Some(session),
                "Page.createIsolatedWorld",
                json!({"frameId":frame,"worldName":"WindowsAxon tools"}),
            )
            .await?;
        world["executionContextId"]
            .as_u64()
            .ok_or_else(|| "Missing browser execution context.".into())
    }

    pub(super) async fn top_frame(&mut self, session: &str) -> Result<String, String> {
        let tree = self
            .call(Some(session), "Page.getFrameTree", json!({}))
            .await?;
        id(&tree["frameTree"]["frame"], "id")
    }
}

pub(super) fn id(value: &Value, field: &str) -> Result<String, String> {
    value[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("The browser did not return {field}."))
}

pub(super) struct BrowserProcess {
    pub(super) cdp: Cdp,
    owned: Option<Child>,
    _profile: Option<tempfile::TempDir>,
}

impl BrowserProcess {
    #[cfg(test)]
    pub(super) fn profile_path(&self) -> &Path {
        self._profile.as_ref().expect("owned test profile").path()
    }

    pub(super) async fn visible(exe: &Path, profile: &Path) -> Result<Self, String> {
        Self::connect(exe, profile, false, None).await
    }

    pub(super) async fn headless(exe: &Path) -> Result<Self, String> {
        let temporary = tempfile::Builder::new()
            .prefix("windowsaxon-cdp-")
            .tempdir()
            .map_err(error)?;
        let profile = temporary.path().to_owned();
        Self::connect(exe, &profile, true, Some(temporary)).await
    }

    async fn connect(
        exe: &Path,
        profile: &Path,
        headless: bool,
        temporary: Option<tempfile::TempDir>,
    ) -> Result<Self, String> {
        tokio::fs::create_dir_all(profile).await.map_err(error)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut launched = false;
        let mut owned = None;
        while Instant::now() < deadline {
            if let Some(endpoint) = endpoint(profile).await
                && let Ok(mut cdp) = Cdp::connect(&endpoint).await
            {
                cdp.call(
                    None,
                    "Browser.setDownloadBehavior",
                    json!({"behavior":"deny"}),
                )
                .await?;
                return Ok(Self {
                    cdp,
                    owned,
                    _profile: temporary,
                });
            }
            if !launched {
                let mut directory = std::ffi::OsString::from("--user-data-dir=");
                directory.push(profile);
                let mut cmd = Command::new(exe);
                cmd.args([
                    "--remote-debugging-port=0",
                    "--remote-debugging-address=127.0.0.1",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-background-networking",
                    "--disable-sync",
                    "--site-per-process",
                ])
                .arg(directory)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
                if headless {
                    cmd.arg("--headless=new")
                        .creation_flags(CREATE_NO_WINDOW.0)
                        .kill_on_drop(true);
                }
                let child = cmd.arg("about:blank").spawn().map_err(error)?;
                if headless {
                    owned = Some(child);
                }
                launched = true;
            }
            if let Some(child) = owned.as_mut()
                && let Some(status) = child.try_wait().map_err(error)?
            {
                return Err(format!(
                    "The headless browser exited during startup: {status}."
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err("Could not connect to WindowsAxon's browser.".into())
    }

    pub(super) async fn close_owned(&mut self) {
        if let Some(child) = &mut self.owned {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.cdp.call(None, "Browser.close", json!({})),
            )
            .await;
            if tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
    }
}

async fn endpoint(profile: &Path) -> Option<String> {
    let path = profile.join("DevToolsActivePort");
    if tokio::fs::metadata(&path).await.ok()?.len() > 1024 {
        return None;
    }
    let file = tokio::fs::read_to_string(path).await.ok()?;
    let mut lines = file.lines();
    let port = lines.next()?.parse::<u16>().ok()?;
    let path = lines.next()?;
    let suffix = path.strip_prefix("/devtools/browser/")?;
    if port == 0 || Uuid::parse_str(suffix).ok()?.hyphenated().to_string() != suffix {
        return None;
    }
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

pub(super) fn executable() -> Result<(&'static str, PathBuf), String> {
    use super::super::registry::value_at;
    let prog = value_at(
        r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
        "ProgId",
    )?;
    let preferred = if prog
        .as_str()
        .is_some_and(|name| name.to_ascii_lowercase().starts_with("chrome"))
    {
        "chrome"
    } else {
        "msedge"
    };
    for channel in [
        preferred,
        if preferred == "chrome" {
            "msedge"
        } else {
            "chrome"
        },
    ] {
        let name = format!("{channel}.exe");
        for hive in ["HKCU", "HKLM"] {
            let key = format!(r"{hive}\Software\Microsoft\Windows\CurrentVersion\App Paths\{name}");
            if let Some(path) = value_at(&key, "")?.as_str().map(PathBuf::from)
                && path.is_absolute()
                && path.is_file()
            {
                return Ok((channel, path));
            }
        }
        let relative = if channel == "chrome" {
            r"Google\Chrome\Application\chrome.exe"
        } else {
            r"Microsoft\Edge\Application\msedge.exe"
        };
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(folder) = std::env::var_os(var) {
                let path = PathBuf::from(folder).join(relative);
                if path.is_absolute() && path.is_file() {
                    return Ok((channel, path));
                }
            }
        }
    }
    Err("Chromium-based Microsoft Edge or Google Chrome is not installed.".into())
}
