use crate::{
    chat::Chat,
    mesh::Snapshot,
    mesh_files::{FileTransport, resolve_peer},
    profile::Profile,
};
use futures_util::future::{BoxFuture, join_all};
use octopus_core::{
    agent::{Agent, AgentError, AgentEvent, ApprovalAnswer, ApprovalPrompter},
    approval::{Decision, RiskLevel, ToolCall, ToolRisk},
    chat::{ChatClient, ToolDefinition},
    settings::ApprovalLevel,
    windows_credentials::WindowsCredentialStore,
};
use octopus_mesh::protocol::{Envelope, RPC_REQUEST, RPC_RESPONSE, RpcRequest, RpcResponse};
use octopus_tools::{ToolSet, ToolSettings};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    task::AbortHandle,
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

pub(crate) const SERVICE: &str = "jobs";
const APPROVAL: &str = "orchestrator.approval";
pub(crate) const MAX_PROMPT_BYTES: usize = 128 * 1024;
const JOB_TIMEOUT: Duration = Duration::from_secs(600);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct Jobs(Arc<Inner>);

struct Inner {
    profile: Profile,
    entries: Mutex<HashMap<(String, String), Entry>>,
    approvals: Mutex<HashMap<String, (String, Chat, u32)>>,
}

struct Entry {
    trace: String,
    created: jiff::Timestamp,
    updated: jiff::Timestamp,
    state: &'static str,
    result: Option<Value>,
    task: Option<AbortHandle>,
    activity: Instant,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for entry in self.entries.get_mut().unwrap().values() {
            if let Some(task) = &entry.task {
                task.abort();
            }
        }
    }
}

impl Jobs {
    pub(crate) fn new(profile: Profile) -> Self {
        Self(Arc::new(Inner {
            profile,
            entries: Mutex::default(),
            approvals: Mutex::default(),
        }))
    }

    pub(crate) fn cancel_incoming(&self) {
        let mut entries = self.0.entries.lock().unwrap();
        for entry in entries.values_mut() {
            if let Some(task) = entry.task.take() {
                task.abort();
                entry.state = "Cancelled";
                entry.updated = jiff::Timestamp::now();
                entry.activity = Instant::now();
            }
        }
    }

    pub(crate) async fn handle(
        &self,
        request: RpcRequest,
        transport: FileTransport,
        local: &str,
    ) -> Option<RpcResponse> {
        if !matches!(
            request.topic.as_str(),
            "job.start" | "job.status" | "job.cancel" | APPROVAL
        ) {
            return None;
        }
        let result = if !(0..=5).contains(&request.hop_count)
            || !request.target_node.eq_ignore_ascii_case(local)
            || request.caller_node.trim().is_empty()
            || Uuid::parse_str(&request.trace_id).is_err()
        {
            Err("Invalid Mesh job context.")
        } else if request.topic == APPROVAL {
            self.approval(&request).await
        } else {
            self.job(&request, transport, local)
        };
        Some(RpcResponse {
            correlation_id: request.correlation_id,
            success: result.is_ok(),
            error: result.as_ref().err().map(|error| (*error).into()),
            payload: result.unwrap_or(Value::Null),
            is_transient: false,
        })
    }

    async fn approval(&self, request: &RpcRequest) -> Result<Value, &'static str> {
        let owner = self
            .0
            .approvals
            .lock()
            .unwrap()
            .get(&request.trace_id)
            .filter(|(peer, ..)| peer.eq_ignore_ascii_case(&request.caller_node))
            .map(|(_, chat, channel)| (chat.clone(), *channel));
        let answer = if let Some((chat, channel)) = owner {
            chat.remote_approval(channel, &request.caller_node, &request.payload)
                .await
        } else {
            ApprovalAnswer::Deny
        };
        Ok(json!({"answer": match answer {
            ApprovalAnswer::Allow => "Allow",
            ApprovalAnswer::AllowForConversation => "AllowForConversation",
            ApprovalAnswer::Deny => "Deny",
        }}))
    }

    fn job(
        &self,
        request: &RpcRequest,
        transport: FileTransport,
        local: &str,
    ) -> Result<Value, &'static str> {
        let id = request.payload["jobId"]
            .as_str()
            .filter(|id| id.len() == 32 && Uuid::parse_str(id).is_ok())
            .map(str::to_owned)
            .or_else(|| {
                (request.topic == "job.start" && request.payload["jobId"].is_null()).then(random)
            })
            .ok_or("Invalid job ID.")?;
        let key = (request.caller_node.to_ascii_lowercase(), id.clone());
        let mut entries = self.0.entries.lock().unwrap();
        entries.retain(|_, entry| {
            entry.task.is_some() || entry.activity.elapsed() < Duration::from_secs(3600)
        });
        let now = jiff::Timestamp::now();
        if entries
            .get(&key)
            .is_some_and(|entry| entry.trace != request.trace_id)
        {
            return Err("Job trace does not match.");
        }
        match request.topic.as_str() {
            "job.start" => {
                if entries.contains_key(&key) {
                    return Ok(json!({"jobId": id}));
                }
                let prompt = request.payload["payload"]["prompt"]
                    .as_str()
                    .filter(|prompt| !prompt.trim().is_empty() && prompt.len() <= MAX_PROMPT_BYTES)
                    .ok_or("Invalid remote prompt.")?
                    .to_owned();
                if request.payload["kind"] != "agent.prompt" {
                    return Err("Unsupported job kind.");
                }
                if entries.len() >= 2048
                    || entries
                        .values()
                        .filter(|entry| entry.task.is_some())
                        .count()
                        >= 8
                {
                    return Err("The node's job queue is full.");
                }
                let inner = Arc::downgrade(&self.0);
                let job = key.clone();
                let profile = self.0.profile.clone();
                let remote = RemoteApproval {
                    target: request.caller_node.clone(),
                    caller: local.into(),
                    id: id.clone(),
                    trace: request.trace_id.clone(),
                    transport,
                };
                let task = tokio::spawn(async move {
                    let result = timeout(JOB_TIMEOUT, execute(profile, prompt, remote))
                        .await
                        .unwrap_or_else(|_| Err("Remote job timed out.".into()));
                    let Some(inner) = inner.upgrade() else {
                        return;
                    };
                    if let Some(entry) = inner.entries.lock().unwrap().get_mut(&job)
                        && entry.state == "Running"
                    {
                        entry.updated = jiff::Timestamp::now();
                        entry.activity = Instant::now();
                        entry.state = "Completed";
                        entry.result = Some(match result {
                            Ok((text, steps)) => {
                                json!({"status": "Answered", "text": text, "steps": steps})
                            }
                            Err(text) => json!({"status": "Failed", "text": text, "steps": 0}),
                        });
                        entry.task = None;
                    }
                });
                entries.insert(
                    key,
                    Entry {
                        trace: request.trace_id.clone(),
                        created: now,
                        updated: now,
                        state: "Running",
                        result: None,
                        task: Some(task.abort_handle()),
                        activity: Instant::now(),
                    },
                );
                Ok(json!({"jobId": id}))
            }
            "job.status" => {
                let entry = entries.get(&key).ok_or("Job was not found.")?;
                Ok(
                    json!({"jobId": id, "kind": "agent.prompt", "state": entry.state,
                    "progress": null, "result": entry.result, "error": if entry.state == "Cancelled" { Some("Cancelled.") } else { None },
                    "traceId": entry.trace, "createdUtc": entry.created, "updatedUtc": entry.updated}),
                )
            }
            _ => {
                if let Some(entry) = entries.get_mut(&key) {
                    if let Some(task) = entry.task.take() {
                        task.abort();
                        entry.state = "Cancelled";
                        entry.updated = now;
                        entry.activity = Instant::now();
                    }
                } else if request.payload["cancelBeforeStart"] == true && entries.len() < 2048 {
                    entries.insert(
                        key,
                        Entry {
                            trace: request.trace_id.clone(),
                            created: now,
                            updated: now,
                            state: "Cancelled",
                            result: None,
                            task: None,
                            activity: Instant::now(),
                        },
                    );
                }
                Ok(json!({}))
            }
        }
    }
}

async fn execute(
    profile: Profile,
    prompt: String,
    mut approval: RemoteApproval,
) -> Result<(String, usize), String> {
    let settings = profile.load()?;
    let client = ChatClient::connect(&settings.models, &WindowsCredentialStore)
        .await
        .map_err(|error| error.to_string())?;
    let mut agent = Agent::new_for_mesh_peer(&client, ApprovalLevel::Ask, &approval.target);
    ToolSet::new(ToolSettings {
        skills_folder: Some(profile.folder.join("skills")),
        data_folder: Some(profile.folder.clone()),
        ..ToolSettings::default()
    })
    .register(&mut agent)
    .map_err(|error| error.to_string())?;
    let mut tools = 0;
    let answer = agent
        .run_with_events(&prompt, 20, &mut approval, |event| {
            if matches!(event, AgentEvent::ToolStarted(_)) {
                tools += 1;
            }
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok((answer, tools))
}

struct RemoteApproval {
    target: String,
    caller: String,
    id: String,
    trace: String,
    transport: FileTransport,
}

impl ApprovalPrompter for RemoteApproval {
    fn ask<'a>(
        &'a mut self,
        call: &'a ToolCall,
        decision: &'a Decision,
    ) -> BoxFuture<'a, ApprovalAnswer> {
        Box::pin(async move {
            let payload = json!({"taskId": self.id, "approvalId": random(), "toolName": call.name,
                "argumentsJson": json!(call.arguments).to_string(), "note": decision.note, "allowForConversation": false});
            let response = rpc(
                &self.transport,
                &self.caller,
                (&self.target, None),
                APPROVAL,
                &self.trace,
                payload,
                Duration::from_secs(180),
            )
            .await;
            match response
                .ok()
                .filter(|reply| reply.success)
                .as_ref()
                .and_then(|reply| reply.payload["answer"].as_str())
            {
                Some("Allow" | "AllowForConversation") => ApprovalAnswer::Allow,
                _ => ApprovalAnswer::Deny,
            }
        })
    }
}

pub(crate) async fn rpc(
    transport: &FileTransport,
    caller: &str,
    (target, instance): (&str, Option<&str>),
    topic: &str,
    trace: &str,
    payload: Value,
    deadline: Duration,
) -> Result<RpcResponse, String> {
    let id = random();
    let request = RpcRequest {
        correlation_id: id.clone(),
        caller_node: caller.into(),
        target_node: target.into(),
        topic: topic.into(),
        payload,
        trace_id: trace.into(),
        hop_count: 1,
    };
    timeout(deadline, async {
        if let FileTransport::Hub(hub) = transport {
            return hub.rpc(request).await.map_err(|error| error.to_string());
        }
        let FileTransport::Peer(peer) = transport else {
            unreachable!()
        };
        let mut channel = peer
            .connect(instance.unwrap_or(target))
            .await
            .map_err(|error| error.to_string())?;
        channel
            .send(Envelope::new(RPC_REQUEST, &request).map_err(|error| error.to_string())?)
            .await
            .map_err(|error| error.to_string())?;
        while let Some(frame) = channel.receive().await.map_err(|error| error.to_string())? {
            if frame.payload["correlationId"] != id {
                return Err("Peer returned an unexpected job response.".into());
            }
            if frame.kind == RPC_RESPONSE {
                return frame.decode().map_err(|error| error.to_string());
            }
            if frame.kind != "rpc_event" {
                return Err("Unexpected Mesh job frame.".into());
            }
        }
        Err("The peer disconnected during the job request.".into())
    })
    .await
    .map_err(|_| "Mesh job request timed out.".to_owned())?
}

fn random() -> String {
    Uuid::new_v4().simple().to_string()
}

struct Outgoing {
    inner: Weak<Inner>,
    transport: FileTransport,
    caller: String,
    target: String,
    instance: Option<String>,
    trace: String,
    id: String,
    terminal: bool,
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.approvals.lock().unwrap().remove(&self.trace);
        }
        if !self.terminal {
            let transport = self.transport.clone();
            let (caller, target, instance, trace, id) = (
                self.caller.clone(),
                self.target.clone(),
                self.instance.clone(),
                self.trace.clone(),
                self.id.clone(),
            );
            tokio::spawn(async move {
                let _ = rpc(
                    &transport,
                    &caller,
                    (&target, instance.as_deref()),
                    "job.cancel",
                    &trace,
                    json!({"jobId": id, "cancelBeforeStart": true}),
                    RPC_TIMEOUT,
                )
                .await;
            });
        }
    }
}

impl Outgoing {
    async fn call(&self, topic: &str, payload: Value) -> Result<RpcResponse, String> {
        rpc(
            &self.transport,
            &self.caller,
            (&self.target, self.instance.as_deref()),
            topic,
            &self.trace,
            payload,
            RPC_TIMEOUT,
        )
        .await
    }

    async fn run(&mut self, prompt: &str) -> Result<Value, String> {
        let started = self
            .call(
                "job.start",
                json!({"jobId": self.id, "kind": "agent.prompt",
            "payload": {"callerNode": self.caller, "prompt": prompt}}),
            )
            .await?;
        if !started.success {
            self.terminal = !started.is_transient;
            return Err(started
                .error
                .unwrap_or_else(|| "The peer refused the job.".into()));
        }
        if let Some(id) = started.payload["jobId"]
            .as_str()
            .filter(|id| Uuid::parse_str(id).is_ok())
        {
            self.id = id.into();
        } else {
            return Err("Invalid remote job ID.".into());
        }
        let mut last_good = Instant::now();
        loop {
            sleep(Duration::from_millis(200)).await;
            match self.call("job.status", json!({"jobId": self.id})).await {
                Ok(status) if status.success => {
                    last_good = Instant::now();
                    match status.payload["state"].as_str() {
                        Some("Queued" | "Running") => continue,
                        Some("Completed") => {
                            self.terminal = true;
                            return Ok(status.payload["result"].clone());
                        }
                        Some("Cancelled" | "Failed") => {
                            self.terminal = true;
                            return Ok(
                                json!({"status": status.payload["state"], "text": status.payload["error"], "steps": 0}),
                            );
                        }
                        _ => return Err("Invalid remote job status.".into()),
                    }
                }
                Ok(status) if !status.is_transient => {
                    return Err(status
                        .error
                        .unwrap_or_else(|| "Could not query the peer job.".into()));
                }
                _ if last_good.elapsed() < Duration::from_secs(60) => continue,
                _ => return Err("The peer did not recover within 60 seconds.".into()),
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    target_node: String,
    prompt: String,
    step_id: Option<String>,
}

async fn step(snapshot: &Snapshot, task: Task, id: String, chat: Chat, channel: u32) -> Value {
    let target = task.target_node.clone();
    let mut trace = String::new();
    let mut job_id = None;
    let result = async {
        let peer = resolve_peer(snapshot, &target)?;
        let jobs = snapshot
            .jobs
            .as_ref()
            .ok_or("Mesh job service is offline.")?;
        let mut job = Outgoing {
            inner: Arc::downgrade(&jobs.0),
            transport: snapshot.files.clone().ok_or("Mesh is offline.")?,
            caller: snapshot.local_node.clone().ok_or("Mesh is offline.")?,
            target: peer.display_name.clone(),
            instance: peer.node_id.clone(),
            trace: random(),
            id: random(),
            terminal: false,
        };
        trace.clone_from(&job.trace);
        jobs.0
            .approvals
            .lock()
            .unwrap()
            .insert(trace.clone(), (job.target.clone(), chat, channel));
        let answer = timeout(JOB_TIMEOUT, job.run(&task.prompt))
            .await
            .map_err(|_| "Remote job timed out.".to_string())?;
        job_id = Some(job.id.clone());
        answer
    }
    .await
    .unwrap_or_else(|text: String| json!({"status": "Failed", "text": text, "steps": 0}));
    let success = matches!(result["status"].as_str(), Some("Answered" | "AskedUser"));
    json!({"stepId": task.step_id.filter(|id| !id.trim().is_empty()).unwrap_or(id),
        "targetNode": target, "jobId": job_id, "traceId": trace,
        "success": success, "status": result["status"], "text": result["text"],
        "steps": result["steps"], "error": if success { Value::Null } else { result["text"].clone() }})
}

pub(crate) async fn prompt_peer(
    snapshot: &Snapshot,
    target: String,
    prompt: String,
    chat: Chat,
    channel: u32,
) -> Result<String, String> {
    let task = Task {
        target_node: target,
        prompt,
        step_id: None,
    };
    let outcome = step(snapshot, task, "step-1".into(), chat, channel).await;
    if outcome["success"] == true {
        outcome["text"]
            .as_str()
            .map(str::to_owned)
            .ok_or("The peer returned no answer.".into())
    } else {
        Err(outcome["error"]
            .as_str()
            .unwrap_or("The peer could not answer.")
            .into())
    }
}

pub(crate) fn register(agent: &mut Agent<'_>, chat: Chat) -> Result<(), AgentError> {
    for (parallel, name, description, properties, required) in [
        (
            false,
            "mesh_run_on_peer",
            "Delegate one task to an online WindowsAxon peer.",
            json!({"targetNode": {"type": "string"}, "prompt": {"type": "string"}, "stepId": {"type": ["string", "null"]}}),
            json!(["targetNode", "prompt"]),
        ),
        (
            true,
            "mesh_run_parallel",
            "Delegate independent tasks in parallel. tasksJson is an array of {targetNode, prompt, stepId?}.",
            json!({"tasksJson": {"type": "string"}}),
            json!(["tasksJson"]),
        ),
    ] {
        let chat = chat.clone();
        agent.add_tool(
            ToolDefinition { name: name.into(), description: description.into(),
                parameters: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}) },
            ToolRisk { level: RiskLevel::Change, outbound: true, policy_driven: false },
            Box::new(move |call| {
                let snapshot = chat.mesh_snapshot();
                let chat = chat.clone();
                Box::pin(async move {
                    let channel = chat.local_channel().ok_or("The chat request has ended.")?;
                    let args = Value::Object(call.arguments.clone());
                    let tasks: Vec<Task> = if parallel {
                        serde_json::from_str(args["tasksJson"].as_str().ok_or("tasksJson is required.")?)
                            .map_err(|error| error.to_string())?
                    } else {
                        vec![serde_json::from_value(args).map_err(|error| error.to_string())?]
                    };
                    if tasks.is_empty() || tasks.len() > 8 || tasks.iter().any(|task| task.prompt.trim().is_empty()) {
                        return Err("Provide 1–8 tasks with nonempty prompts.".into());
                    }
                    let outcomes = join_all(tasks.into_iter().enumerate().map(|(index, task)| {
                        step(&snapshot, task, format!("step-{}", index + 1), chat.clone(), channel)
                    })).await;
                    if parallel {
                        let succeeded = outcomes.iter().filter(|outcome| outcome["success"] == true).count();
                        Ok(json!({"total": outcomes.len(), "succeeded": succeeded, "outcomes": outcomes}).to_string())
                    } else {
                        Ok(outcomes.first().unwrap().to_string())
                    }
                })
            }),
        )?;
    }
    Ok(())
}
