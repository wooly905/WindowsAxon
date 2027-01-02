use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use url::{Host, Url};

macro_rules! setting_enum {
    ($name:ident, $default:ident, $($index:literal => $variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
        pub enum $name { $($variant),+ }

        impl Default for $name {
            fn default() -> Self { Self::$default }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
                let value = Value::deserialize(input)?;
                $(
                    if value.as_u64() == Some($index)
                        || value.as_str().is_some_and(|text|
                            text.trim().eq_ignore_ascii_case(stringify!($variant))
                            || text.trim() == stringify!($index))
                    {
                        return Ok(Self::$variant);
                    }
                )+
                Err(serde::de::Error::custom(concat!("Invalid ", stringify!($name))))
            }
        }
    };
}

setting_enum!(EndpointApi, Automatic, 0 => Automatic, 1 => ChatCompletions, 2 => Responses);
setting_enum!(ApprovalLevel, Read, 0 => Ask, 1 => Read, 2 => Local, 3 => All);
setting_enum!(StepMode, Structured, 0 => Structured, 1 => Native);
setting_enum!(ArgsSchemaMode, PerTool, 0 => PerTool, 1 => Free);
setting_enum!(ToolSelectionMode, Groups, 0 => Groups, 1 => All, 2 => SubAgents);

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct EndpointSettings {
    #[serde(default)]
    pub api: EndpointApi,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub context_windows: BTreeMap<String, i32>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ChatSettings {
    pub endpoint: String,
    pub model: String,
    pub step_mode: StepMode,
    pub args_schema: ArgsSchemaMode,
    pub thinking: bool,
    pub reasoning_effort: Option<String>,
    pub reasoning_effort_when_thinking_off: Option<String>,
    pub tool_selection: ToolSelectionMode,
    pub max_active_tools: i32,
    pub auto_approve_tools: bool,
    pub approve_all_tools: bool,
    pub approval_level: Option<ApprovalLevel>,
    pub allowed_private_hosts: Vec<String>,
    pub mcp_servers: Vec<McpServerSettings>,
    pub personal_instructions: Option<String>,
    pub mesh: Map<String, Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            endpoint: "local".into(),
            model: "auto".into(),
            step_mode: StepMode::Structured,
            args_schema: ArgsSchemaMode::PerTool,
            thinking: true,
            reasoning_effort: Some("medium".into()),
            reasoning_effort_when_thinking_off: Some("none".into()),
            tool_selection: ToolSelectionMode::Groups,
            max_active_tools: 14,
            auto_approve_tools: true,
            approve_all_tools: false,
            approval_level: None,
            allowed_private_hosts: Vec::new(),
            mcp_servers: Vec::new(),
            personal_instructions: None,
            mesh: Map::new(),
            extra: Map::new(),
        }
    }
}

impl ChatSettings {
    pub fn approval_level(&self) -> ApprovalLevel {
        self.approval_level.unwrap_or({
            if self.approve_all_tools {
                ApprovalLevel::All
            } else if self.auto_approve_tools {
                ApprovalLevel::Read
            } else {
                ApprovalLevel::Ask
            }
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct McpServerSettings {
    pub name: String,
    pub description: Option<String>,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub tools: Vec<String>,
    pub enabled: bool,
    pub auto_approve: bool,
    pub headers: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Default for McpServerSettings {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: None,
            url: None,
            command: None,
            args: Vec::new(),
            tools: Vec::new(),
            enabled: true,
            auto_approve: false,
            headers: BTreeMap::new(),
            extra: Map::new(),
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Settings {
    #[serde(default, rename = "Models")]
    pub models: ModelSettings,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ModelSettings {
    pub endpoints: BTreeMap<String, EndpointSettings>,
    pub chat: ChatSettings,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            endpoints: BTreeMap::from([(
                "local".into(),
                EndpointSettings {
                    api: EndpointApi::Automatic,
                    base_url: "http://localhost:11434/v1".into(),
                    api_key: None,
                    models: Vec::new(),
                    context_windows: BTreeMap::new(),
                    extra: Map::new(),
                },
            )]),
            chat: ChatSettings::default(),
            extra: Map::new(),
        }
    }
}

impl Settings {
    pub fn load(json: &str) -> serde_json::Result<Self> {
        let mut root: Value = serde_json::from_str(json.strip_prefix('\u{feff}').unwrap_or(json))?;
        let mut legacy_window = None;
        if let Some(models) = root.get_mut("Models") {
            if models.is_null() {
                *models = Value::Object(Map::new());
            }
            normalize_keys(models, &["Endpoints", "Chat"]);
            if let Some(endpoints) = models.get_mut("Endpoints").and_then(Value::as_object_mut) {
                for endpoint in endpoints.values_mut() {
                    normalize_keys(
                        endpoint,
                        &["Api", "BaseUrl", "ApiKey", "Models", "ContextWindows"],
                    );
                }
            }
            if let Some(chat) = models.get_mut("Chat") {
                if chat.is_null() {
                    *chat = Value::Object(Map::new());
                }
                normalize_keys(
                    chat,
                    &[
                        "Endpoint",
                        "Model",
                        "StepMode",
                        "ArgsSchema",
                        "Thinking",
                        "ReasoningEffort",
                        "ReasoningEffortWhenThinkingOff",
                        "ToolSelection",
                        "MaxActiveTools",
                        "AutoApproveTools",
                        "ApproveAllTools",
                        "ApprovalLevel",
                        "AllowedPrivateHosts",
                        "McpServers",
                        "PersonalInstructions",
                        "Mesh",
                        "ContextWindow",
                    ],
                );
                if let Some(chat) = chat.as_object_mut() {
                    if let Some(mesh) = chat.get_mut("Mesh") {
                        normalize_keys(
                            mesh,
                            &[
                                "Mode",
                                "Enabled",
                                "HubUrl",
                                "NodeName",
                                "Token",
                                "PairKey",
                                "Consensus",
                            ],
                        );
                        if let Some(consensus) = mesh.get_mut("Consensus") {
                            normalize_keys(consensus, &["ClusterId", "VoterId", "Voters"]);
                        }
                    }
                    legacy_window = chat
                        .remove("ContextWindow")
                        .map(serde_json::from_value::<Option<i32>>)
                        .transpose()?
                        .flatten();
                }
                if let Some(servers) = chat.get_mut("McpServers").and_then(Value::as_array_mut) {
                    for server in servers {
                        normalize_keys(
                            server,
                            &[
                                "Name",
                                "Description",
                                "Url",
                                "Command",
                                "Args",
                                "Tools",
                                "Enabled",
                                "AutoApprove",
                                "Headers",
                            ],
                        );
                    }
                }
            }
        }
        let mut settings: Self = serde_json::from_value(root)?;
        let models = &mut settings.models;
        if models.endpoints.is_empty() {
            models.endpoints = ModelSettings::default().endpoints;
        }
        if let Some(size) = legacy_window.filter(|size| *size > 0 && *size != 16384)
            && let Some(endpoint) = models.endpoints.get_mut(&models.chat.endpoint)
        {
            endpoint
                .context_windows
                .entry(models.chat.model.clone())
                .or_insert(size);
        }
        Ok(settings)
    }
}

impl ModelSettings {
    pub fn chat_endpoint(&self) -> Option<&EndpointSettings> {
        self.endpoints.get(&self.chat.endpoint)
    }
}

fn normalize_keys(value: &mut Value, names: &[&str]) {
    if let Some(fields) = value.as_object_mut() {
        let keys: Vec<_> = fields.keys().cloned().collect();
        for key in keys {
            if let Some(&name) = names.iter().find(|name| name.eq_ignore_ascii_case(&key))
                && key != name
                && let Some(value) = fields.remove(&key)
            {
                fields.entry(name).or_insert(value);
            }
        }
    }
}

pub trait SecretStore {
    fn read(&self, name: &str) -> std::io::Result<String>;
}

impl<F: Fn(&str) -> std::io::Result<String>> SecretStore for F {
    fn read(&self, name: &str) -> std::io::Result<String> {
        self(name)
    }
}

pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub fn may_send_secret(url: &Url) -> bool {
    url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url))
}

pub(crate) fn http_endpoint(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

pub(crate) fn credential_name(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("credential:")
        .filter(|name| !name.is_empty())
}
