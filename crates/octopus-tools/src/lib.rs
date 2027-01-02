use octopus_core::{
    agent::{Agent, AgentError, ToolOutput, ToolOutputHandler},
    approval::{ApprovalPolicy, RiskLevel, ToolRisk},
    chat::ToolDefinition,
};
use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use std::{future::Future, path::PathBuf};

mod arithmetic;
mod documents;
mod files;
mod network;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::elevated;
#[cfg(windows)]
pub use windows::{ScheduledScripts, TaskAlerts, TerminalBuffer, task_alerts};

type ToolResult = Result<String, String>;

#[derive(Clone)]
pub struct ToolSettings {
    /// Personal skills directory that tools cannot modify.
    pub skills_folder: Option<PathBuf>,
    /// Absolute PDFium 8125 library path. Defaults to the library next to the executable.
    pub pdfium_library: Option<PathBuf>,
    /// Context window of the active model, used to size document output.
    pub context_window: usize,
    /// WindowsAxon data folder. Defaults to the current user's WindowsAxon folder.
    pub data_folder: Option<PathBuf>,
    /// Existing Chat.AllowedPrivateHosts values for headless web lookup.
    pub allowed_private_hosts: Vec<String>,
    #[cfg(windows)]
    pub terminal: TerminalBuffer,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            skills_folder: None,
            pdfium_library: None,
            context_window: 16_384,
            data_folder: None,
            allowed_private_hosts: Vec::new(),
            #[cfg(windows)]
            terminal: TerminalBuffer::default(),
        }
    }
}

struct Tool {
    definition: ToolDefinition,
    risk: ToolRisk,
    handler: ToolOutputHandler,
}

#[derive(Default)]
pub struct ToolSet {
    tools: Vec<Tool>,
    #[cfg(windows)]
    scheduled_scripts: ScheduledScripts,
    #[cfg(windows)]
    script_author: Option<windows::ScriptAuthor>,
    #[cfg(windows)]
    browser_rule: windows::BrowserRule,
}

impl ToolSet {
    pub fn new(settings: ToolSettings) -> Self {
        let mut set = Self::default();
        #[cfg(windows)]
        windows::register(
            &mut set,
            settings.data_folder.clone(),
            &settings.allowed_private_hosts,
            settings.terminal.clone(),
            settings.skills_folder.clone(),
        );
        files::register(&mut set, settings.skills_folder.clone());
        documents::register(&mut set, settings);
        arithmetic::register(&mut set);
        network::register(&mut set);
        set
    }

    pub fn definitions(&self) -> impl Iterator<Item = (&ToolDefinition, ToolRisk)> {
        let definitions = self.tools.iter().map(|tool| (&tool.definition, tool.risk));
        #[cfg(windows)]
        let definitions = definitions.chain(
            self.script_author
                .iter()
                .map(|author| (author.definition(), READ)),
        );
        definitions
    }

    /// Returns the draft store that the host's script authoring workflow can populate.
    #[cfg(windows)]
    pub fn scheduled_scripts(&self) -> ScheduledScripts {
        self.scheduled_scripts.clone()
    }

    pub fn register(self, agent: &mut Agent<'_>) -> Result<(), AgentError> {
        #[cfg(windows)]
        {
            agent.add_rule(windows::ClipboardRule);
            agent.add_rule(windows::ScheduleRule(self.scheduled_scripts));
            agent.add_rule(self.browser_rule);
            agent.add_rule(windows::MaintenanceApproval);
            if let Some(author) = self.script_author {
                author.register(agent)?;
            }
        }
        for tool in self.tools {
            agent.add_output_tool(tool.definition, tool.risk, tool.handler)?;
        }
        Ok(())
    }

    pub fn configure_approval(&self, approvals: &mut ApprovalPolicy) {
        #[cfg(windows)]
        {
            approvals.add_rule(windows::ClipboardRule);
            approvals.add_rule(windows::ScheduleRule(self.scheduled_scripts.clone()));
            approvals.add_rule(self.browser_rule.clone());
            approvals.add_rule(windows::MaintenanceApproval);
        }
        for (definition, risk) in self.definitions() {
            approvals.add_tool(definition.name.clone(), risk);
        }
    }

    fn add<A, F, Fut>(&mut self, name: &str, description: &str, risk: ToolRisk, run: F)
    where
        A: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ToolResult> + Send + 'static,
    {
        self.add_output(name, description, risk, move |args| {
            let result = run(args);
            async move { result.await.map(Into::into) }
        });
    }

    fn add_output<A, F, Fut>(&mut self, name: &str, description: &str, risk: ToolRisk, run: F)
    where
        A: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(A) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ToolOutput, String>> + Send + 'static,
    {
        let handler: ToolOutputHandler = Box::new(move |call| {
            let args = serde_json::from_value(serde_json::Value::Object(call.arguments.clone()));
            match args {
                Ok(args) => Box::pin(run(args)),
                Err(error) => {
                    Box::pin(async move { Err(format!("Invalid tool arguments: {error}")) })
                }
            }
        });
        self.tools.push(Tool {
            definition: definition::<A>(name, description),
            risk,
            handler,
        });
    }

    fn sync<A, F>(&mut self, name: &str, description: &str, risk: ToolRisk, run: F)
    where
        A: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(A) -> ToolResult + Send + Sync + 'static,
    {
        self.sync_output(name, description, risk, move |args| {
            run(args).map(Into::into)
        });
    }

    fn sync_output<A, F>(&mut self, name: &str, description: &str, risk: ToolRisk, run: F)
    where
        A: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(A) -> Result<ToolOutput, String> + Send + Sync + 'static,
    {
        let run = std::sync::Arc::new(run);
        self.add_output(name, description, risk, move |args| {
            let run = run.clone();
            async move {
                tokio::task::spawn_blocking(move || run(args))
                    .await
                    .map_err(error)?
            }
        });
    }
}

fn definition<A: JsonSchema>(name: &str, description: &str) -> ToolDefinition {
    let mut parameters = schema_for!(A).to_value();
    if let Some(schema) = parameters.as_object_mut() {
        schema.remove("$schema");
        schema.remove("title");
    }
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters,
    }
}

const READ: ToolRisk = ToolRisk {
    level: RiskLevel::Read,
    policy_driven: false,
    outbound: false,
};
const CHANGE: ToolRisk = ToolRisk {
    level: RiskLevel::Change,
    ..READ
};
#[cfg(windows)]
const DANGER: ToolRisk = ToolRisk {
    level: RiskLevel::Danger,
    ..READ
};
const SENSITIVE: ToolRisk = ToolRisk {
    policy_driven: true,
    ..READ
};
const OUTBOUND: ToolRisk = ToolRisk {
    outbound: true,
    ..SENSITIVE
};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct NoArgs {}

fn error(value: impl std::fmt::Display) -> String {
    value.to_string()
}

fn json_result(value: impl serde::Serialize) -> ToolResult {
    serde_json::to_string(&value).map_err(error)
}
