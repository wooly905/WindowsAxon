use crate::{
    agent::{Agent, AgentError},
    approval::{ApprovalRule, Decision, RiskLevel, ToolCall, ToolRisk},
    chat::ToolDefinition,
    settings::{McpServerSettings, SecretStore, credential_name, http_endpoint, may_send_secret},
};
use reqwest::{
    Client,
    header::{HeaderName, HeaderValue},
    redirect::Policy,
};
use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, ProtocolVersion,
        Tool,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use std::{collections::HashSet, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum McpError {
    #[error("Invalid MCP server name.")]
    ServerName,
    #[error("MCP server '{0}' must set either Url or Command.")]
    Transport(String),
    #[error("MCP server '{0}' needs an HTTP or HTTPS URL without embedded credentials.")]
    InvalidUrl(String),
    #[error("MCP server '{0}' must use HTTPS or loopback HTTP to send headers with secrets.")]
    InsecureHeaders(String),
    #[error("MCP server '{0}' has invalid HTTP headers or credential references.")]
    InvalidHeaders(String),
    #[error("Could not read the MCP credential: {0}")]
    Credential(std::io::Error),
    #[error("Invalid MCP tool name '{0}'.")]
    ToolName(String),
    #[error("MCP server '{0}' is disabled.")]
    Disabled(String),
    #[error("Could not start the MCP server: {0}")]
    Process(#[from] std::io::Error),
    #[error("Could not create the MCP HTTP client: {0}")]
    Http(#[from] reqwest::Error),
    #[error("MCP connection failed: {0}")]
    Connect(String),
    #[error("MCP request failed: {0}")]
    Request(#[from] rmcp::ServiceError),
    #[error("The MCP operation timed out.")]
    Timeout,
    #[error("The MCP call requires additional input or task handling.")]
    IncompleteCall,
}

pub struct McpServer {
    settings: McpServerSettings,
    client: RunningService<RoleClient, ClientConfig>,
    tools: Vec<Tool>,
}

impl McpServer {
    pub async fn connect(
        settings: McpServerSettings,
        secrets: &impl SecretStore,
    ) -> Result<Self, McpError> {
        if !settings.enabled {
            return Err(McpError::Disabled(settings.name));
        }
        if settings.name.is_empty()
            || settings.name.len() > 20
            || !settings
                .name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(McpError::ServerName);
        }
        for name in &settings.tools {
            let qualified = tool_name(&settings.name, name);
            if !valid_tool_name(&qualified) {
                return Err(McpError::ToolName(qualified));
            }
        }
        tokio::time::timeout(Duration::from_secs(20), Self::open(settings, secrets))
            .await
            .map_err(|_| McpError::Timeout)?
    }

    async fn open(
        settings: McpServerSettings,
        secrets: &impl SecretStore,
    ) -> Result<Self, McpError> {
        let client_config =
            ClientConfig::default().with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE);
        let client = match (settings.url.as_deref(), settings.command.as_deref()) {
            (Some(raw), None) => {
                let url = http_endpoint(raw)
                    .ok_or_else(|| McpError::InvalidUrl(settings.name.clone()))?;
                if !settings.headers.is_empty() && !may_send_secret(&url) {
                    return Err(McpError::InsecureHeaders(settings.name.clone()));
                }
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                config.reinit_on_expired_session = false;
                for (name, reference) in &settings.headers {
                    let invalid = || McpError::InvalidHeaders(settings.name.clone());
                    let name = HeaderName::try_from(name.as_str()).map_err(|_| invalid())?;
                    let reference = credential_name(reference).ok_or_else(invalid)?;
                    let mut value = HeaderValue::try_from(
                        secrets.read(reference).map_err(McpError::Credential)?,
                    )
                    .map_err(|_| invalid())?;
                    value.set_sensitive(true);
                    config.custom_headers.insert(name, value);
                }
                let http = Client::builder().redirect(Policy::none()).build()?;
                client_config
                    .serve(StreamableHttpClientTransport::with_client(http, config))
                    .await
            }
            (None, Some(command)) if !command.trim().is_empty() && settings.headers.is_empty() => {
                let mut process = Command::new(command);
                process.args(&settings.args);
                client_config.serve(TokioChildProcess::new(process)?).await
            }
            _ => return Err(McpError::Transport(settings.name)),
        }
        .map_err(|error| McpError::Connect(error.to_string()))?;
        let mut tools = match client.list_all_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                let _ = client.cancel().await;
                return Err(error.into());
            }
        };
        tools.retain(|tool| {
            (settings.tools.is_empty()
                || settings.tools.iter().any(|name| name == tool.name.as_ref()))
                && valid_tool_name(&tool_name(&settings.name, &tool.name))
        });
        Ok(Self {
            settings,
            client,
            tools,
        })
    }

    pub fn missing_tools(&self) -> impl Iterator<Item = &str> {
        self.settings
            .tools
            .iter()
            .map(String::as_str)
            .filter(|name| !self.tools.iter().any(|tool| tool.name == *name))
    }

    pub fn register(self: &Arc<Self>, agent: &mut Agent<'_>) -> Result<(), AgentError> {
        let trusted = self.settings.auto_approve;
        let risk = ToolRisk {
            level: if trusted {
                RiskLevel::Read
            } else {
                RiskLevel::Change
            },
            outbound: !trusted,
            policy_driven: true,
        };
        let mut names = HashSet::new();
        for tool in &self.tools {
            let name = tool_name(&self.settings.name, &tool.name);
            let definition = ToolDefinition {
                name: name.clone(),
                description: tool.description.as_deref().unwrap_or_default().into(),
                parameters: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
            };
            names.insert(name);
            let server = Arc::clone(self);
            let remote_name = tool.name.clone();
            agent.add_tool(
                definition,
                risk,
                Box::new(move |call| {
                    let server = Arc::clone(&server);
                    let params = CallToolRequestParams::new(remote_name.clone())
                        .with_arguments(call.arguments.clone());
                    Box::pin(async move {
                        let result = server
                            .call(params)
                            .await
                            .map_err(|error| error.to_string())?;
                        serde_json::to_string(&result).map_err(|error| error.to_string())
                    })
                }),
            )?;
        }
        let note = self
            .settings
            .url
            .as_ref()
            .map(|url| format!("at {url}"))
            .unwrap_or_else(|| {
                format!(
                    ", a program on this computer ({})",
                    self.settings.command.as_deref().unwrap_or_default()
                )
            });
        let note = if note.starts_with(',') {
            format!(
                "The arguments will be sent to MCP server '{}'{}.",
                self.settings.name, note
            )
        } else {
            format!(
                "The arguments will be sent to MCP server '{}' {note}.",
                self.settings.name
            )
        };
        agent.add_rule(McpRule {
            names,
            trusted,
            note,
        });
        Ok(())
    }

    async fn call(&self, params: CallToolRequestParams) -> Result<CallToolResult, McpError> {
        let result =
            tokio::time::timeout(Duration::from_secs(60), self.client.call_tool_once(params))
                .await
                .map_err(|_| McpError::Timeout)??;
        match result {
            CallToolResponse::Complete(result) => Ok(result),
            _ => Err(McpError::IncompleteCall),
        }
    }
}

struct McpRule {
    names: HashSet<String>,
    trusted: bool,
    note: String,
}

impl ApprovalRule for McpRule {
    fn applies_to(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    fn decide(&self, _call: &ToolCall) -> Decision {
        if self.trusted {
            Decision::AUTO
        } else {
            Decision {
                note: Some(self.note.clone()),
                ..Decision::ASK
            }
        }
    }

    fn always_asks(&self, _call: &ToolCall) -> bool {
        !self.trusted
    }
}

fn tool_name(server: &str, name: &str) -> String {
    format!("mcp_{server}_{name}")
}

fn valid_tool_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}
