use crate::{
    mesh::{self, Mesh, Snapshot},
    mesh_files::resolve_peer,
    mesh_jobs,
    profile::{CredentialChanges, CredentialStatus, Profile, prepare_credentials},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use octopus_core::{
    agent::{Agent, AgentEvent, ApprovalAnswer, ApprovalPrompter},
    approval::{Decision, RiskLevel, ToolCall, ToolRisk},
    chat::{ChatClient, ToolDefinition},
    mcp::McpServer,
    settings::Settings,
    windows_credentials::WindowsCredentialStore,
};
use octopus_tools::{TerminalBuffer, ToolSet, ToolSettings};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};
use tauri::{State, ipc::Channel};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

#[derive(Clone)]
pub struct Chat {
    pub profile: Profile,
    mesh: watch::Receiver<Snapshot>,
    inner: Arc<Mutex<Session>>,
    terminal: TerminalBuffer,
}

#[derive(Default)]
struct Session {
    worker: Option<Worker>,
    active: HashMap<ChatKey, Active>,
    peer_chats: HashMap<PeerChatKey, VecDeque<PeerTurn>>,
    shutting_down: bool,
}

type PeerChatKey = (String, Option<String>);
type ChatKey = Option<PeerChatKey>;
const PEER_CONTEXT_BYTES: usize = 32 * 1024;
const PEER_CONTEXT_TURNS: usize = 8;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerTarget {
    name: String,
    node_id: Option<String>,
}

impl PeerTarget {
    fn chat_key(&self) -> PeerChatKey {
        (self.name.to_ascii_lowercase(), self.node_id.clone())
    }
}

#[derive(Serialize)]
struct PeerTurn {
    request: String,
    reply: String,
}

struct Worker {
    sender: mpsc::Sender<Run>,
    task: tauri::async_runtime::JoinHandle<()>,
}

struct Active {
    cancel: Option<oneshot::Sender<()>>,
    approval: Option<PendingApproval>,
    events: Channel<UiEvent>,
    approval_queue: Arc<tokio::sync::Mutex<()>>,
    remote: Option<tauri::async_runtime::JoinHandle<()>>,
}

struct PendingApproval {
    id: Uuid,
    answer: oneshot::Sender<ApprovalAnswer>,
    allow_for_conversation: bool,
}

struct Run {
    chat_key: ChatKey,
    prompt: String,
    peer: Option<String>,
    events: Channel<UiEvent>,
    cancel: oneshot::Receiver<()>,
    answer: Option<String>,
    tools: Vec<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiEvent {
    Text {
        text: String,
    },
    Peer {
        name: String,
    },
    Tool {
        name: String,
    },
    Result {
        name: String,
        text: String,
        images: Vec<String>,
    },
    Approval {
        id: String,
        name: String,
        arguments: String,
        note: Option<String>,
        remember: bool,
    },
    Answer {
        html: String,
    },
    Error {
        text: String,
    },
    Stopped,
    Done,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Allow,
    Remember,
    Deny,
}

#[derive(Serialize)]
pub struct SettingsView {
    settings: Settings,
    credentials: CredentialStatus,
    version: String,
}

impl SettingsView {
    fn new(mut settings: Settings, app: &tauri::AppHandle) -> Self {
        let credentials = CredentialStatus::redact(&mut settings);
        Self {
            settings,
            credentials,
            version: app.package_info().version.to_string(),
        }
    }
}

impl Chat {
    pub fn new(
        profile: Profile,
        mesh: watch::Receiver<Snapshot>,
        terminal: TerminalBuffer,
    ) -> Self {
        Self {
            profile,
            mesh,
            inner: Arc::default(),
            terminal,
        }
    }

    pub(crate) fn mesh_snapshot(&self) -> Snapshot {
        self.mesh.borrow().clone()
    }

    pub(crate) fn local_channel(&self) -> Option<u32> {
        self.inner
            .lock()
            .unwrap()
            .active
            .get(&None)
            .filter(|run| run.cancel.is_some())
            .map(|run| run.events.id())
    }

    pub(crate) async fn remote_approval(
        &self,
        channel: u32,
        peer: &str,
        payload: &Value,
    ) -> ApprovalAnswer {
        let Some(name) = payload["toolName"]
            .as_str()
            .filter(|name| !name.is_empty() && name.len() <= 128)
        else {
            return ApprovalAnswer::Deny;
        };
        let Some(arguments) = payload["argumentsJson"]
            .as_str()
            .filter(|args| args.len() <= 128 * 1024)
        else {
            return ApprovalAnswer::Deny;
        };
        let queue = self
            .inner
            .lock()
            .unwrap()
            .active_channel(channel)
            .filter(|active| active.cancel.is_some())
            .map(|active| active.approval_queue.clone());
        let Some(queue) = queue else {
            return ApprovalAnswer::Deny;
        };
        let _queue = queue.lock().await;
        let (answer, response) = oneshot::channel();
        let id = Uuid::new_v4();
        {
            let mut session = self.inner.lock().unwrap();
            let Some(active) = session.active_channel(channel).filter(|run| {
                Arc::ptr_eq(&run.approval_queue, &queue)
                    && run.cancel.is_some()
                    && run.approval.is_none()
            }) else {
                return ApprovalAnswer::Deny;
            };
            let note = match payload["note"].as_str() {
                Some(note) => format!("Remote tool request from {peer}. {note}"),
                None => format!("Remote tool request from {peer}."),
            };
            if active
                .events
                .send(UiEvent::Approval {
                    id: id.to_string(),
                    name: name.into(),
                    arguments: arguments.into(),
                    note: Some(note),
                    remember: false,
                })
                .is_err()
            {
                return ApprovalAnswer::Deny;
            }
            active.approval = Some(PendingApproval {
                id,
                answer,
                allow_for_conversation: false,
            });
        }
        let answer = tokio::time::timeout(std::time::Duration::from_secs(175), response)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(ApprovalAnswer::Deny);
        let mut session = self.inner.lock().unwrap();
        if let Some(active) = session.active_channel(channel)
            && active
                .approval
                .as_ref()
                .is_some_and(|pending| pending.id == id)
        {
            active.approval = None;
        }
        answer
    }

    pub async fn shutdown(&self) {
        let (worker, remotes) = {
            let mut session = self.inner.lock().unwrap();
            session.shutting_down = true;
            let remotes = session
                .active
                .values_mut()
                .filter_map(|active| {
                    active.cancel();
                    active.remote.take()
                })
                .collect::<Vec<_>>();
            (session.worker.take(), remotes)
        };
        if let Some(Worker { sender, task }) = worker {
            drop(sender);
            let _ = task.await;
        }
        for task in remotes {
            let _ = task.await;
        }
    }

    async fn run_peer(self, mut run: Run, snapshot: Snapshot, target: String, message: String) {
        if let Some(name) = &run.peer {
            let _ = run.events.send(UiEvent::Peer { name: name.clone() });
        }
        let message_to_send = match run.chat_key.as_ref() {
            Some(key) => {
                let session = self.inner.lock().unwrap();
                continuing_prompt(&message, session.peer_chats.get(key))
            }
            None => message.clone(),
        };
        let event = tokio::select! {
            biased;
            _ = &mut run.cancel => UiEvent::Stopped,
            result = mesh_jobs::prompt_peer(&snapshot, target, message_to_send, self.clone(), run.events.id()) => match result {
                Ok(text) => {
                    let html = markdown(&text);
                    if let Some(key) = &run.chat_key {
                        let mut session = self.inner.lock().unwrap();
                        let turns = session.peer_chats.entry(key.clone()).or_default();
                        turns.push_back(PeerTurn { request: message, reply: text.clone() });
                        while turns.len() > PEER_CONTEXT_TURNS
                            || turns.iter().map(|turn| turn.request.len() + turn.reply.len()).sum::<usize>() > PEER_CONTEXT_BYTES
                        {
                            turns.pop_front();
                        }
                    }
                    run.answer = Some(text);
                    UiEvent::Answer { html }
                }
                Err(text) => UiEvent::Error { text },
            }
        };
        self.finish(run, event, false);
    }

    async fn worker(self, mut runs: mpsc::Receiver<Run>) {
        let Some(mut first) = runs.recv().await else {
            return;
        };
        let connection = tokio::select! {
            biased;
            _ = &mut first.cancel => Err(UiEvent::Stopped),
            result = async {
                let settings = self.profile.load().map_err(|text| UiEvent::Error { text })?;
                let client = ChatClient::connect(&settings.models, &WindowsCredentialStore)
                    .await
                    .map_err(|error| UiEvent::Error { text: error.to_string() })?;
                Ok((client, settings))
            } => result,
        };
        let (client, settings) = match connection {
            Ok(value) => value,
            Err(event) => return self.finish(first, event, true),
        };
        let created = tokio::select! {
            biased;
            _ = &mut first.cancel => Err(UiEvent::Stopped),
            result = self.create_agent(&client, settings) => {
                result.map_err(|text| UiEvent::Error { text })
            }
        };
        let mut agent = match created {
            Ok(agent) => agent,
            Err(event) => return self.finish(first, event, true),
        };
        let result = self.run(&mut agent, &mut first).await;
        self.finish(first, result, false);
        while let Some(mut run) = runs.recv().await {
            let result = self.run(&mut agent, &mut run).await;
            self.finish(run, result, false);
        }
    }

    fn finish(&self, run: Run, event: UiEvent, reset: bool) {
        let kind = match event {
            UiEvent::Answer { .. } => "answered",
            UiEvent::Stopped => "cancelled",
            _ => "failed",
        };
        let node = self
            .mesh
            .borrow()
            .local_node
            .clone()
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .unwrap_or_default();
        let mut session = self.inner.lock().unwrap();
        if let Err(error) = crate::history::append(
            &self.profile.folder,
            &node,
            run.peer.as_deref(),
            &run.prompt,
            run.answer.as_deref().unwrap_or_default(),
            kind,
            run.tools,
        ) {
            let _ = run.events.send(UiEvent::Error {
                text: format!("Could not save chat history: {error}"),
            });
        }
        session.active.remove(&run.chat_key);
        if reset {
            session.worker = None;
        }
        let _ = run.events.send(event);
        let _ = run.events.send(UiEvent::Done);
    }

    async fn create_agent<'a>(
        &self,
        client: &'a ChatClient,
        settings: Settings,
    ) -> Result<Agent<'a>, String> {
        let chat = &settings.models.chat;
        let mut agent = Agent::new(client, chat.approval_level());
        if let Some(instructions) = &chat.personal_instructions {
            agent.push_system(instructions);
        }
        crate::skills::register(&mut agent, self.profile.folder.clone())
            .map_err(|error| error.to_string())?;
        let context_window = settings
            .models
            .chat_endpoint()
            .and_then(|endpoint| endpoint.context_windows.get(&chat.model))
            .and_then(|size| usize::try_from(*size).ok())
            .filter(|size| *size > 0)
            .unwrap_or_else(|| ToolSettings::default().context_window);
        ToolSet::new(ToolSettings {
            skills_folder: Some(self.profile.folder.join("skills")),
            data_folder: Some(self.profile.folder.clone()),
            context_window,
            allowed_private_hosts: chat.allowed_private_hosts.clone(),
            terminal: self.terminal.clone(),
            ..ToolSettings::default()
        })
        .register(&mut agent)
        .map_err(|error| error.to_string())?;
        let mesh = self.mesh.clone();
        agent.add_tool(
            ToolDefinition {
                name: "mesh_list_peers".into(),
                description: "List online WindowsAxon computers on the Mesh and their supported services.".into(),
                parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            ToolRisk { level: RiskLevel::Read, outbound: false, policy_driven: false },
            Box::new(move |_| {
                let snapshot = mesh.borrow();
                let output = json!({
                    "connected": snapshot.connected,
                    "status": snapshot.status,
                    "localNode": snapshot.local_node,
                    "peers": snapshot.peers,
                }).to_string();
                Box::pin(async move { Ok(output) })
            }),
        ).map_err(|error| error.to_string())?;
        crate::result_tools::register(&mut agent, self.mesh.clone())
            .map_err(|error| error.to_string())?;
        crate::mesh_files::register(
            &mut agent,
            self.mesh.clone(),
            self.profile.folder.join("received"),
        )
        .map_err(|error| error.to_string())?;
        crate::mesh_jobs::register(&mut agent, self.clone()).map_err(|error| error.to_string())?;
        if matches!(
            crate::mesh::Config::parse(&chat.mesh),
            Ok(crate::mesh::Config::Hub { .. })
        ) {
            crate::hub_files::register(&mut agent, self.mesh.clone(), self.profile.folder.clone())
                .map_err(|error| error.to_string())?;
        }
        for settings in settings
            .models
            .chat
            .mcp_servers
            .into_iter()
            .filter(|s| s.enabled)
        {
            let name = settings.name.clone();
            let server = McpServer::connect(settings, &WindowsCredentialStore)
                .await
                .map_err(|error| format!("MCP {name}: {error}"))?;
            Arc::new(server)
                .register(&mut agent)
                .map_err(|error| error.to_string())?;
        }
        Ok(agent)
    }

    async fn run(&self, agent: &mut Agent<'_>, run: &mut Run) -> UiEvent {
        let mut approvals = Approvals {
            session: &self.inner,
            events: &run.events,
        };
        let request = agent.run_with_events(&run.prompt, 20, &mut approvals, |event| {
            let event = match event {
                AgentEvent::Text(text) => UiEvent::Text { text: text.into() },
                AgentEvent::ToolStarted(call) => {
                    run.tools.push(call.name.clone());
                    UiEvent::Tool {
                        name: call.name.clone(),
                    }
                }
                AgentEvent::ToolFinished(call, output) => UiEvent::Result {
                    name: call.name.clone(),
                    text: output.text.chars().take(16_384).collect(),
                    images: output
                        .png_images
                        .iter()
                        .map(|image| STANDARD.encode(image))
                        .collect(),
                },
            };
            let _ = run.events.send(event);
        });
        tokio::select! {
            biased;
            _ = &mut run.cancel => UiEvent::Stopped,
            result = request => match result {
                Ok(text) => {
                    let html = markdown(&text);
                    run.answer = Some(text);
                    UiEvent::Answer { html }
                },
                Err(error) => UiEvent::Error { text: error.to_string() },
            },
        }
    }
}

impl Session {
    fn active_channel(&mut self, channel: u32) -> Option<&mut Active> {
        self.active
            .values_mut()
            .find(|active| active.events.id() == channel)
    }
}

impl Active {
    fn cancel(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.approval = None;
    }
}

struct Approvals<'a> {
    session: &'a Mutex<Session>,
    events: &'a Channel<UiEvent>,
}

impl ApprovalPrompter for Approvals<'_> {
    fn ask<'a>(
        &'a mut self,
        call: &'a ToolCall,
        decision: &'a Decision,
    ) -> BoxFuture<'a, ApprovalAnswer> {
        Box::pin(async move {
            let (answer, response) = oneshot::channel();
            let id = Uuid::new_v4();
            {
                let mut session = self.session.lock().unwrap();
                let Some(active) = session
                    .active_channel(self.events.id())
                    .filter(|active| active.cancel.is_some() && active.approval.is_none())
                else {
                    return ApprovalAnswer::Deny;
                };
                active.approval = Some(PendingApproval {
                    id,
                    answer,
                    allow_for_conversation: decision.allow_for_conversation,
                });
            }
            if self
                .events
                .send(UiEvent::Approval {
                    id: id.to_string(),
                    name: call.name.clone(),
                    arguments: serde_json::to_string_pretty(&call.arguments)
                        .expect("JSON arguments"),
                    note: decision.note.clone(),
                    remember: decision.allow_for_conversation,
                })
                .is_err()
            {
                return ApprovalAnswer::Deny;
            }
            response.await.unwrap_or(ApprovalAnswer::Deny)
        })
    }
}

pub(crate) fn markdown(text: &str) -> String {
    let mut result = String::new();
    let events = Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH)
        .filter_map(|event| match event {
            Event::Html(text) | Event::InlineHtml(text) => Some(Event::Text(text)),
            Event::Start(Tag::Link { .. } | Tag::Image { .. })
            | Event::End(TagEnd::Link | TagEnd::Image) => None,
            event => Some(event),
        });
    html::push_html(&mut result, events);
    result
}

fn peer_mention<'a, 'b>(
    input: &'a str,
    names: impl Iterator<Item = &'b str>,
) -> Option<(&'a str, &'a str)> {
    let text = input.trim_start().strip_prefix('@')?;
    if text.chars().next().is_none_or(char::is_whitespace) {
        return None;
    }
    let separator = |ch: char| ch.is_whitespace() || matches!(ch, ',' | ':' | ';');
    let matched = names
        .filter_map(|name| {
            let target = text.get(..name.len())?;
            let rest = &text[name.len()..];
            (!target.is_empty()
                && target.eq_ignore_ascii_case(name)
                && rest.chars().next().is_none_or(separator))
            .then_some((target, rest))
        })
        .max_by_key(|(target, _)| target.len());
    let (target, rest) =
        matched.unwrap_or_else(|| text.split_at(text.find(separator).unwrap_or(text.len())));
    (!target.is_empty()).then(|| (target, rest.trim_start_matches(separator).trim_end()))
}

fn continuing_prompt(prompt: &str, history: Option<&VecDeque<PeerTurn>>) -> String {
    const PREFIX: &str = "Use the earlier turns as context for this conversation. Respond to the latest request only.\nEarlier turns (JSON):\n[";
    const SUFFIX: &str = "]\nLatest request:\n";
    let mut budget =
        mesh_jobs::MAX_PROMPT_BYTES.saturating_sub(PREFIX.len() + SUFFIX.len() + prompt.len());
    let mut recent = Vec::new();
    for turn in history.into_iter().flatten().rev() {
        let entry = json!(turn).to_string();
        if entry.len() + 1 > budget {
            break;
        }
        budget -= entry.len() + 1;
        recent.push(entry);
    }
    if recent.is_empty() {
        return prompt.into();
    }
    recent.reverse();
    format!("{PREFIX}{}{SUFFIX}{prompt}", recent.join(","))
}

#[tauri::command]
pub fn send_message(
    chat: State<'_, Chat>,
    prompt: String,
    events: Channel<UiEvent>,
    target_peer: Option<PeerTarget>,
) -> Result<(), String> {
    let mut prompt = prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err("Enter a message.".into());
    }
    let mut session = chat.inner.lock().unwrap();
    if session.shutting_down {
        return Err("WindowsAxon is closing.".into());
    }
    let chat_key = target_peer.as_ref().map(PeerTarget::chat_key);
    if session.active.contains_key(&chat_key) || session.active_channel(events.id()).is_some() {
        return Err("A response is already in progress in this conversation.".into());
    }
    let snapshot = chat.mesh_snapshot();
    let names = snapshot
        .peers
        .iter()
        .map(|peer| peer.display_name.as_str())
        .chain(snapshot.local_node.as_deref());
    let mention = target_peer
        .is_none()
        .then(|| peer_mention(&prompt, names))
        .flatten();
    let destination = if let Some(selected) = &target_peer {
        if !snapshot.connected {
            return Err(format!("Networking is offline. {}", snapshot.status));
        }
        let target = selected.node_id.as_deref().unwrap_or(&selected.name);
        let peer = resolve_peer(&snapshot, target)?;
        if !peer.display_name.eq_ignore_ascii_case(&selected.name)
            || peer.node_id != selected.node_id
        {
            return Err("The selected computer changed. Select it again before sending.".into());
        }
        Some((target.to_owned(), peer.display_name.clone(), prompt.clone()))
    } else if let Some((target, message)) = mention {
        if message.is_empty() {
            return Err(format!("Enter a request after @{target}."));
        }
        if snapshot
            .local_node
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(target))
        {
            prompt = message.into();
            None
        } else {
            if !snapshot.connected {
                return Err(format!("Networking is offline. {}", snapshot.status));
            }
            let peer = resolve_peer(&snapshot, target)?;
            Some((
                target.to_owned(),
                peer.display_name.clone(),
                message.to_owned(),
            ))
        }
    } else {
        None
    };
    let (cancel, receiver) = oneshot::channel();
    let mut active = Active {
        cancel: Some(cancel),
        approval: None,
        events: events.clone(),
        approval_queue: Arc::default(),
        remote: None,
    };
    let run = Run {
        chat_key: chat_key.clone(),
        prompt,
        peer: destination.as_ref().map(|(_, peer, _)| peer.clone()),
        events,
        cancel: receiver,
        answer: None,
        tools: Vec::new(),
    };
    if let Some((target, _, message)) = destination {
        active.remote = Some(tauri::async_runtime::spawn(
            chat.inner()
                .clone()
                .run_peer(run, snapshot, target, message),
        ));
        session.active.insert(chat_key, active);
        return Ok(());
    }
    let worker = session.worker.get_or_insert_with(|| {
        let (sender, runs) = mpsc::channel(1);
        let task = tauri::async_runtime::spawn(chat.inner().clone().worker(runs));
        Worker { sender, task }
    });
    worker
        .sender
        .try_send(run)
        .map_err(|error| error.to_string())?;
    session.active.insert(chat_key, active);
    Ok(())
}

#[tauri::command]
pub fn answer_approval(
    chat: State<'_, Chat>,
    channel: u32,
    id: String,
    choice: Choice,
) -> Result<(), String> {
    let id = Uuid::parse_str(&id).map_err(|error| error.to_string())?;
    let mut session = chat.inner.lock().unwrap();
    let active = session
        .active_channel(channel)
        .ok_or("This approval has expired.")?;
    let pending = active
        .approval
        .as_ref()
        .filter(|pending| pending.id == id)
        .ok_or("This approval has expired.")?;
    let answer = match choice {
        Choice::Allow => ApprovalAnswer::Allow,
        Choice::Deny => ApprovalAnswer::Deny,
        Choice::Remember if pending.allow_for_conversation => ApprovalAnswer::AllowForConversation,
        Choice::Remember => return Err("This tool requires approval each time.".into()),
    };
    let pending = active.approval.take().unwrap();
    pending
        .answer
        .send(answer)
        .map_err(|_| "This approval has expired.".into())
}

#[tauri::command]
pub fn stop_chat(chat: State<'_, Chat>, channel: u32) {
    if let Some(active) = chat.inner.lock().unwrap().active_channel(channel) {
        active.cancel();
    }
}

#[tauri::command]
pub fn new_chat(chat: State<'_, Chat>, target_peer: Option<PeerTarget>) -> Result<(), String> {
    let mut session = chat.inner.lock().unwrap();
    let chat_key = target_peer.as_ref().map(PeerTarget::chat_key);
    if session.active.contains_key(&chat_key) {
        return Err("Stop the current response first.".into());
    }
    if let Some(key) = chat_key {
        session.peer_chats.remove(&key);
    } else {
        session.worker = None;
    }
    Ok(())
}

#[tauri::command]
pub fn load_settings(chat: State<'_, Chat>, app: tauri::AppHandle) -> Result<SettingsView, String> {
    Ok(SettingsView::new(chat.profile.load()?, &app))
}

#[tauri::command]
pub fn save_settings(
    chat: State<'_, Chat>,
    mesh: State<'_, Mesh>,
    app: tauri::AppHandle,
    settings: String,
    credentials: Option<CredentialChanges>,
) -> Result<SettingsView, String> {
    let mut settings = Settings::load(&settings).map_err(|error| error.to_string())?;
    let mut session = chat.inner.lock().unwrap();
    if !session.active.is_empty() {
        return Err("Stop the current response before saving settings.".into());
    }
    let previous = chat.profile.load()?;
    let pending = prepare_credentials(&mut settings, &previous, credentials.unwrap_or_default())?;
    let config = mesh::Config::parse(&settings.models.chat.mesh)?;
    chat.profile.save(&settings, &pending)?;
    mesh.apply(config);
    session.worker = None;
    session.peer_chats.clear();
    Ok(SettingsView::new(settings, &app))
}

#[cfg(test)]
mod tests {
    use super::{markdown, peer_mention};

    #[test]
    fn peer_mentions_match_the_longest_name_and_preserve_the_request() {
        let names = ["computer", "Computer A", "Computer A Lab"];
        assert_eq!(
            peer_mention(
                " @computer a lab , what's your ip address? ",
                names.into_iter()
            ),
            Some(("computer a lab", "what's your ip address?"))
        );
        assert_eq!(
            peer_mention("@other-pc: check disk", names.into_iter()),
            Some(("other-pc", "check disk"))
        );
        assert_eq!(
            peer_mention("@Computer A", names.into_iter()),
            Some(("Computer A", ""))
        );
        for input in ["email me@example.com", "@", "@ not a mention"] {
            assert_eq!(peer_mention(input, names.into_iter()), None);
        }
    }

    #[test]
    fn markdown_renders_formatting_without_loading_model_content() {
        let html = markdown(
            "# Answer\n\n**bold**\n\n[x](javascript:alert) ![alt](https://example.com/x)\n\n<script>bad()</script>",
        );
        assert!(html.contains("<h1>Answer</h1>"));
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("x alt"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script") && !html.contains("href=") && !html.contains("src="));
    }
}
