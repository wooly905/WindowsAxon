use crate::approval::ToolCall;
use crate::settings::{
    ArgsSchemaMode, EndpointApi, ModelSettings, SecretStore, StepMode, credential_name,
    http_endpoint, is_loopback, may_send_secret,
};
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use thiserror::Error;
use url::Url;

#[derive(Debug, Error)]
pub enum ChatError {
    #[error("Model endpoint '{0}' is not defined in Models.Endpoints.")]
    UnknownEndpoint(String),
    #[error("The model endpoint must be an HTTP or HTTPS URL without embedded credentials.")]
    InvalidEndpoint,
    #[error("Re-enter the API key in Settings.")]
    InvalidCredential,
    #[error("Could not read the model API credential: {0}")]
    Credential(#[from] std::io::Error),
    #[error("WindowsAxon does not send an API key over http to a non-loopback address. Use https.")]
    InsecureCredential,
    #[error("Model request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Model endpoint returned HTTP {0}.")]
    Status(StatusCode, bool),
    #[error("Invalid model streaming event: {0}")]
    InvalidEvent(#[from] serde_json::Error),
    #[error("Model stream ended before it completed.")]
    Incomplete,
    #[error("The model did not complete the requested tool-calling flow.")]
    InvalidToolCall,
    #[error("The model did not return a valid structured step.")]
    InvalidStep,
    #[error("The model reported an unsuccessful completion.")]
    FailedCompletion,
    #[error("Unable to decode the model event stream.")]
    EventStream,
    #[error("Neither Responses nor Chat Completions supports the required tool-calling flow.")]
    UnsupportedApi,
    #[error("The model capability probe timed out.")]
    ProbeTimeout,
}

#[derive(Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug)]
pub enum ChatEvent {
    TextDelta(String),
    Completed(Turn),
}

#[derive(Debug)]
pub struct Turn {
    pub text: String,
    pub calls: Vec<ToolCall>,
    history: Vec<Value>,
}

#[derive(Clone)]
pub struct ChatClient {
    http: Client,
    base_url: Url,
    api: EndpointApi,
    model: String,
    key: Option<String>,
    effort: Option<String>,
    pub(crate) step_mode: StepMode,
    pub(crate) args_schema: ArgsSchemaMode,
}

impl ChatClient {
    pub async fn connect(
        settings: &ModelSettings,
        secrets: &impl SecretStore,
    ) -> Result<Self, ChatError> {
        let endpoint = settings
            .chat_endpoint()
            .ok_or_else(|| ChatError::UnknownEndpoint(settings.chat.endpoint.clone()))?;
        let base_url = http_endpoint(&endpoint.base_url).ok_or(ChatError::InvalidEndpoint)?;
        let key = match endpoint.api_key.as_deref().filter(|key| !key.is_empty()) {
            Some(reference) => {
                let name = credential_name(reference).ok_or(ChatError::InvalidCredential)?;
                if !may_send_secret(&base_url) {
                    return Err(ChatError::InsecureCredential);
                }
                Some(secrets.read(name)?)
            }
            None => None,
        };
        let chat = &settings.chat;
        let mut effort = if chat.thinking {
            chat.reasoning_effort.clone()
        } else {
            chat.reasoning_effort_when_thinking_off.clone()
        };
        if !chat.thinking
            && effort.as_deref() == Some("none")
            && (endpoint.api != EndpointApi::ChatCompletions || !is_loopback(&base_url))
        {
            effort = None;
        }
        let mut client = Self {
            http: Client::builder()
                .redirect(Policy::none())
                .read_timeout(Duration::from_secs(300))
                .build()?,
            base_url,
            api: endpoint.api,
            model: chat.model.clone(),
            key,
            effort,
            step_mode: if endpoint.api == EndpointApi::ChatCompletions {
                chat.step_mode
            } else {
                StepMode::Native
            },
            args_schema: chat.args_schema,
        };
        if client.api == EndpointApi::Automatic {
            client.api = EndpointApi::Responses;
            match client.probe_with_timeout().await {
                Ok(()) => {}
                Err(error) if allows_fallback(&error) => {
                    client.api = EndpointApi::ChatCompletions;
                    match client.probe_with_timeout().await {
                        Ok(()) => {}
                        Err(error) if allows_fallback(&error) => {
                            return Err(ChatError::UnsupportedApi);
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(client)
    }

    pub fn api(&self) -> EndpointApi {
        self.api
    }

    pub fn remote_host(&self) -> Option<String> {
        (!is_loopback(&self.base_url))
            .then(|| self.base_url.host_str().unwrap_or_default().to_owned())
    }

    pub fn conversation(&self) -> Conversation<'_> {
        Conversation {
            client: self,
            history: Vec::new(),
            attachments: None,
        }
    }

    /// Generates text with a fresh history and no tools.
    pub async fn complete_text(
        &self,
        instructions: &str,
        prompt: &str,
        max_output_tokens: u32,
    ) -> Result<String, ChatError> {
        let history = [
            json!({"role":"system", "content":instructions}),
            json!({"role":"user", "content":prompt}),
        ];
        let turn =
            read_turn(self.stream(&history, &[], None, None, Some(max_output_tokens))).await?;
        if !turn.calls.is_empty() {
            return Err(ChatError::InvalidToolCall);
        }
        Ok(turn.text)
    }

    fn stream<'a>(
        &'a self,
        history: &'a [Value],
        tools: &'a [ToolDefinition],
        forced: Option<&'a str>,
        schema: Option<&'a Value>,
        max_output_tokens: Option<u32>,
    ) -> impl Stream<Item = Result<ChatEvent, ChatError>> + 'a {
        async_stream::try_stream! {
            let responses = self.api == EndpointApi::Responses;
            let mut url = self.base_url.clone();
            url.path_segments_mut().map_err(|_| ChatError::InvalidEndpoint)?
                .pop_if_empty().extend(if responses { &["responses"][..] } else { &["chat", "completions"][..] });
            let mut body = json!({"model": self.model, "stream": true});
            if let Some(limit) = max_output_tokens {
                body[if responses { "max_output_tokens" } else { "max_completion_tokens" }] = json!(limit);
            }
            body[if responses { "input" } else { "messages" }] = json!(history);
            if responses {
                body["store"] = json!(false);
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
            if let Some(effort) = &self.effort {
                if responses {
                    body["reasoning"] = json!({"effort": effort});
                } else {
                    body["reasoning_effort"] = json!(effort);
                }
            }
            if !tools.is_empty() {
                body["tools"] = json!(tools.iter().map(|tool| wire_tool(tool, responses)).collect::<Vec<_>>());
            }
            if let Some(name) = forced {
                body["tool_choice"] = if responses { json!({"type":"function", "name":name}) }
                    else { json!({"type":"function", "function":{"name":name}}) };
            }
            if let Some(schema) = schema {
                body["response_format"] = json!({"type":"json_schema","json_schema":{"name":"step","schema":schema}});
            }

            let mut request = self.http.post(url).header("Accept", "text/event-stream").json(&body);
            if let Some(key) = &self.key {
                request = request.bearer_auth(key);
            }
            let response = request.send().await?;
            let status = response.status();
            if !status.is_success() {
                let compatibility = if matches!(status.as_u16(), 400 | 404 | 405 | 422 | 501) {
                    let mut response = response;
                    let mut detail = Vec::new();
                    while let Some(chunk) = response.chunk().await? {
                        let available = 65536 - detail.len();
                        detail.extend_from_slice(&chunk[..chunk.len().min(available)]);
                        if detail.len() == 65536 {
                            break;
                        }
                    }
                    is_compatibility_status(status, &detail)
                } else {
                    false
                };
                Err(ChatError::Status(status, compatibility))?;
                unreachable!();
            }
            let mut events = response.bytes_stream().eventsource();
            let mut text = String::new();
            let mut calls = BTreeMap::<usize, WireCall>::new();
            let mut chat_finished = false;
            while let Some(event) = events.next().await {
                let event = event.map_err(|_| ChatError::EventStream)?;
                if !responses && event.data == "[DONE]" {
                    if !chat_finished {
                        Err(ChatError::Incomplete)?;
                    }
                    yield ChatEvent::Completed(chat_turn(text, calls)?);
                    return;
                }
                let value: Value = serde_json::from_str(&event.data)?;
                if value.get("error").is_some_and(|error| !error.is_null()) {
                    Err(ChatError::FailedCompletion)?;
                }
                let delta = if responses {
                    match value["type"].as_str() {
                        Some("response.completed") => {
                            yield ChatEvent::Completed(responses_turn(text, value)?);
                            return;
                        }
                        Some("error" | "response.failed" | "response.incomplete") => Err(ChatError::FailedCompletion)?,
                        Some("response.output_text.delta" | "response.refusal.delta") => value["delta"].as_str(),
                        _ => None,
                    }
                } else if let Some(choice) = value["choices"].get(0) {
                    if chat_finished {
                        Err(ChatError::FailedCompletion)?;
                    }
                    let delta = &choice["delta"];
                    if let Some(parts) = delta["tool_calls"].as_array() {
                        for part in parts {
                            let index = part["index"].as_u64()
                                .and_then(|index| usize::try_from(index).ok()).ok_or(ChatError::InvalidToolCall)?;
                            calls.entry(index).or_default().append(part)?;
                        }
                    }
                    match choice["finish_reason"].as_str() {
                        Some("stop") if calls.is_empty() => chat_finished = true,
                        Some("tool_calls") if !calls.is_empty() => chat_finished = true,
                        Some(_) => Err(ChatError::FailedCompletion)?,
                        None => {}
                    }
                    delta["content"].as_str().or_else(|| delta["refusal"].as_str())
                } else {
                    None
                };
                if let Some(delta) = delta.filter(|delta| !delta.is_empty()) {
                    text.push_str(delta);
                    yield ChatEvent::TextDelta(delta.to_owned());
                }
            }
            Err(ChatError::Incomplete)?;
        }
    }

    async fn probe_with_timeout(&self) -> Result<(), ChatError> {
        tokio::time::timeout(Duration::from_secs(60), self.probe())
            .await
            .map_err(|_| ChatError::ProbeTimeout)?
    }

    async fn probe(&self) -> Result<(), ChatError> {
        let tool = ToolDefinition {
            name: "windowsaxon_api_probe".into(),
            description: "Return a capability test token.".into(),
            parameters: json!({"type":"object", "properties":{}, "additionalProperties":false}),
        };
        let mut conversation = self.conversation();
        conversation.push_user(&format!(
            "Call {} once with no arguments. Then reply with only its result.",
            tool.name
        ));
        let first = read_turn(self.stream(
            &conversation.history,
            std::slice::from_ref(&tool),
            Some(&tool.name),
            None,
            None,
        ))
        .await?;
        let [call] = first.calls.as_slice() else {
            return Err(ChatError::InvalidToolCall);
        };
        if call.name != tool.name || !call.arguments.is_empty() {
            return Err(ChatError::InvalidToolCall);
        }
        let id = call.id.clone();
        conversation.record_turn(first);
        let token = uuid::Uuid::new_v4().simple().to_string();
        conversation.record_result(&id, &token);
        let second = read_turn(conversation.stream(&[])).await?;
        if !second.calls.is_empty() || !second.text.contains(&token) {
            return Err(ChatError::InvalidToolCall);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Conversation<'a> {
    client: &'a ChatClient,
    history: Vec<Value>,
    attachments: Option<ToolAttachments>,
}

#[derive(Clone)]
struct ToolAttachments {
    slot: usize,
    call_id: String,
    urls: Vec<String>,
    structured: bool,
}

impl Conversation<'_> {
    pub(crate) fn chat_client(&self) -> &ChatClient {
        self.client
    }

    pub fn push_user(&mut self, text: &str) {
        self.attachments = None;
        self.history.push(json!({"role":"user", "content":text}));
    }

    pub fn push_system(&mut self, text: &str) {
        self.history.push(json!({"role":"system", "content":text}));
    }

    pub fn stream<'a>(
        &'a self,
        tools: &'a [ToolDefinition],
    ) -> impl Stream<Item = Result<ChatEvent, ChatError>> + 'a {
        async_stream::stream! {
            let history = self.request_history();
            let stream = self.client.stream(&history, tools, None, None, None);
            futures_util::pin_mut!(stream);
            while let Some(event) = stream.next().await {
                yield event;
            }
        }
    }

    pub(crate) async fn structured_reply(
        &self,
        instructions: &str,
        schema: &Value,
    ) -> Result<String, ChatError> {
        let mut history = vec![json!({"role":"system","content":instructions})];
        history.extend_from_slice(&self.request_history());
        read_turn(self.client.stream(&history, &[], None, Some(schema), None))
            .await
            .map(|turn| turn.text)
    }

    pub(crate) fn push_assistant(&mut self, text: &str) {
        self.history
            .push(json!({"role":"assistant","content":text}));
    }

    pub fn record_turn(&mut self, turn: Turn) {
        self.history.extend(turn.history);
    }

    pub(crate) fn record_result(&mut self, id: &str, output: &str) -> usize {
        let result = if self.client.api == EndpointApi::Responses {
            json!({"type":"function_call_output", "call_id":id, "output":output})
        } else {
            json!({"role":"tool", "tool_call_id":id, "content":output})
        };
        let index = self.history.len();
        self.history.push(result);
        index
    }

    pub(crate) fn record_observation(&mut self, call: &ToolCall, output: &str) -> usize {
        let index = self.history.len();
        self.history.push(observation(&call.name, &call.id, output));
        index
    }

    pub(crate) fn update_result(
        &mut self,
        index: usize,
        call: &ToolCall,
        output: &crate::agent::ToolOutput,
        structured: bool,
    ) {
        use base64::{Engine, engine::general_purpose::STANDARD};

        self.attachments = (!output.png_images.is_empty()).then(|| ToolAttachments {
            slot: index,
            call_id: call.id.clone(),
            urls: output
                .png_images
                .iter()
                .map(|png| format!("data:image/png;base64,{}", STANDARD.encode(png)))
                .collect(),
            structured,
        });
        if structured {
            self.history[index] = observation(&call.name, &call.id, &output.text);
        } else {
            let field = if self.client.api == EndpointApi::Responses {
                "output"
            } else {
                "content"
            };
            self.history[index][field] = json!(output.text);
        }
    }

    fn request_history(&self) -> std::borrow::Cow<'_, [Value]> {
        let Some(attachments) = &self.attachments else {
            return (&self.history[..]).into();
        };
        let mut history = self.history.clone();
        let responses = self.client.api == EndpointApi::Responses;
        let field = if responses && !attachments.structured {
            "output"
        } else {
            "content"
        };
        let text = if !responses && !attachments.structured {
            format!("Images attached to tool result {}.", attachments.call_id)
        } else {
            history[attachments.slot][field]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        let mut parts =
            vec![json!({"type": if responses { "input_text" } else { "text" }, "text": text})];
        parts.extend(attachments.urls.iter().map(|url| {
            if responses {
                json!({"type":"input_image", "image_url":url, "detail":"auto"})
            } else {
                json!({"type":"image_url", "image_url":{"url":url}})
            }
        }));
        if !responses && !attachments.structured {
            // Chat Completions requires all text tool results before an image-bearing user message.
            history.push(json!({"role":"user", "content":parts}));
        } else {
            history[attachments.slot][field] = json!(parts);
        }
        history.into()
    }
}

fn observation(tool: &str, id: &str, output: &str) -> Value {
    let content = json!({"observation":{"tool":tool,"call_id":id,"output":output}});
    json!({"role":"user","content":content.to_string()})
}

async fn read_turn(
    stream: impl Stream<Item = Result<ChatEvent, ChatError>>,
) -> Result<Turn, ChatError> {
    futures_util::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        if let ChatEvent::Completed(turn) = event? {
            return Ok(turn);
        }
    }
    Err(ChatError::Incomplete)
}

fn wire_tool(tool: &ToolDefinition, responses: bool) -> Value {
    let definition =
        json!({"name":tool.name, "description":tool.description, "parameters":tool.parameters});
    if responses {
        let mut definition = definition;
        definition["type"] = json!("function");
        definition["strict"] = json!(false);
        definition
    } else {
        json!({"type":"function", "function":definition})
    }
}

#[derive(Default, Deserialize)]
struct WireCall {
    #[serde(rename = "call_id")]
    id: String,
    name: String,
    arguments: String,
}

impl WireCall {
    fn append(&mut self, part: &Value) -> Result<(), ChatError> {
        if part["type"].as_str().is_some_and(|kind| kind != "function") {
            return Err(ChatError::InvalidToolCall);
        }
        if let Some(id) = part["id"].as_str() {
            self.id.push_str(id);
        }
        if let Some(name) = part["function"]["name"].as_str() {
            self.name.push_str(name);
        }
        if let Some(arguments) = part["function"]["arguments"].as_str() {
            self.arguments.push_str(arguments);
        }
        Ok(())
    }

    fn parse(self) -> Result<ToolCall, ChatError> {
        if self.id.is_empty() || self.name.is_empty() {
            return Err(ChatError::InvalidToolCall);
        }
        let arguments =
            serde_json::from_str(&self.arguments).map_err(|_| ChatError::InvalidToolCall)?;
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
        })
    }
}

fn chat_turn(text: String, wire_calls: BTreeMap<usize, WireCall>) -> Result<Turn, ChatError> {
    let mut message = json!({"role":"assistant", "content":text});
    if !wire_calls.is_empty() {
        message["tool_calls"] = json!(wire_calls.values().map(|call| {
            json!({"id":call.id, "type":"function", "function":{"name":call.name, "arguments":call.arguments}})
        }).collect::<Vec<_>>());
    }
    let calls = wire_calls
        .into_values()
        .map(WireCall::parse)
        .collect::<Result<_, _>>()?;
    turn(text, calls, vec![message])
}

fn responses_turn(text: String, mut value: Value) -> Result<Turn, ChatError> {
    let Value::Array(history) = value["response"]["output"].take() else {
        return Err(ChatError::Incomplete);
    };
    let calls = history
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| serde_json::from_value::<WireCall>(item.clone())?.parse())
        .collect::<Result<_, _>>()?;
    turn(text, calls, history)
}

fn turn(text: String, calls: Vec<ToolCall>, history: Vec<Value>) -> Result<Turn, ChatError> {
    let mut ids = std::collections::HashSet::new();
    if calls.iter().any(|call| !ids.insert(&call.id)) {
        return Err(ChatError::InvalidToolCall);
    }
    Ok(Turn {
        text,
        calls,
        history,
    })
}

fn allows_fallback(error: &ChatError) -> bool {
    matches!(
        error,
        ChatError::Status(_, true) | ChatError::InvalidToolCall
    )
}

fn is_compatibility_status(status: StatusCode, detail: &[u8]) -> bool {
    let parsed: Value = serde_json::from_slice(detail).unwrap_or_default();
    let error = &parsed["error"];
    let message = error["message"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| String::from_utf8_lossy(detail).to_ascii_lowercase());
    let unsupported = [
        "not supported",
        "does not support",
        "unsupported",
        "only supported",
    ]
    .iter()
    .any(|term| message.contains(term));
    let capability = unsupported
        && (matches!(error["param"].as_str(), Some("tools" | "tool_choice"))
            || [
                "endpoint",
                "responses",
                "chat/completions",
                "tool calling",
                "function calling",
            ]
            .iter()
            .any(|term| message.contains(term)));
    if matches!(
        error["code"].as_str(),
        Some("model_not_found" | "model_not_available")
    ) || (error["param"] == "model" && !capability)
    {
        return false;
    }
    matches!(status.as_u16(), 405 | 501)
        || matches!(
            error["code"].as_str(),
            Some("unsupported_endpoint" | "unsupported_api")
        )
        || capability
        || (status == StatusCode::NOT_FOUND && !message.contains("model"))
}
