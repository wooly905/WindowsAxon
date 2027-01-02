use crate::{
    approval::{ApprovalPolicy, ApprovalRule, Decision, Outcome, ToolCall, ToolRisk},
    chat::{ChatClient, ChatError, ChatEvent, Conversation, ToolDefinition, Turn},
    settings::{ApprovalLevel, ArgsSchemaMode, StepMode},
    structured::{Step, StructuredRequest},
};
use futures_util::{StreamExt, future::BoxFuture};
use std::collections::BTreeMap;
use thiserror::Error;

pub type ToolHandler =
    Box<dyn for<'a> Fn(&'a ToolCall) -> BoxFuture<'a, Result<String, String>> + Send + Sync>;

pub type ToolOutputHandler =
    Box<dyn for<'a> Fn(&'a ToolCall) -> BoxFuture<'a, Result<ToolOutput, String>> + Send + Sync>;

#[derive(Default)]
pub struct ToolOutput {
    pub text: String,
    pub png_images: Vec<Vec<u8>>,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            png_images: Vec::new(),
        }
    }
}

pub enum ApprovalAnswer {
    Allow,
    AllowForConversation,
    Deny,
}

pub trait ApprovalPrompter {
    fn ask<'a>(
        &'a mut self,
        call: &'a ToolCall,
        decision: &'a Decision,
    ) -> BoxFuture<'a, ApprovalAnswer>;
}

pub enum AgentEvent<'a> {
    Text(&'a str),
    ToolStarted(&'a ToolCall),
    ToolFinished(&'a ToolCall, &'a ToolOutput),
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error(transparent)]
    Chat(#[from] ChatError),
    #[error("The conversation reached its tool round limit.")]
    StepLimit,
    #[error("Tool '{0}' is already registered.")]
    DuplicateTool(String),
}

pub struct Agent<'a> {
    conversation: Conversation<'a>,
    policy: ApprovalPolicy,
    tools: BTreeMap<String, (ToolDefinition, ToolOutputHandler)>,
    structured: Option<ArgsSchemaMode>,
}

impl<'a> Agent<'a> {
    pub fn new(client: &'a ChatClient, level: ApprovalLevel) -> Self {
        Self::with_destination(client, level, client.remote_host())
    }

    pub fn new_for_mesh_peer(client: &'a ChatClient, level: ApprovalLevel, peer: &str) -> Self {
        let destination = client.remote_host().map_or_else(
            || peer.to_owned(),
            |provider| format!("{peer} (model endpoint {provider})"),
        );
        Self::with_destination(client, level, Some(destination))
    }

    fn with_destination(
        client: &'a ChatClient,
        level: ApprovalLevel,
        destination: Option<String>,
    ) -> Self {
        Self {
            conversation: client.conversation(),
            policy: ApprovalPolicy::new(level, destination),
            tools: BTreeMap::new(),
            structured: (client.step_mode == StepMode::Structured).then_some(client.args_schema),
        }
    }

    pub fn push_system(&mut self, text: &str) {
        self.conversation.push_system(text);
    }

    pub fn chat_client(&self) -> &ChatClient {
        self.conversation.chat_client()
    }

    pub fn add_rule(&mut self, rule: impl ApprovalRule + 'static) {
        self.policy.add_rule(rule);
    }

    pub fn add_tool(
        &mut self,
        definition: ToolDefinition,
        risk: ToolRisk,
        handler: ToolHandler,
    ) -> Result<(), AgentError> {
        self.add_output_tool(
            definition,
            risk,
            Box::new(move |call| {
                let pending = handler(call);
                Box::pin(async move { pending.await.map(Into::into) })
            }),
        )
    }

    pub fn add_output_tool(
        &mut self,
        definition: ToolDefinition,
        risk: ToolRisk,
        handler: ToolOutputHandler,
    ) -> Result<(), AgentError> {
        let name = definition.name.clone();
        let std::collections::btree_map::Entry::Vacant(entry) = self.tools.entry(name.clone())
        else {
            return Err(AgentError::DuplicateTool(name));
        };
        entry.insert((definition, handler));
        self.policy.add_tool(name, risk);
        Ok(())
    }

    pub async fn run(
        &mut self,
        prompt: &str,
        max_tool_rounds: usize,
        approvals: &mut impl ApprovalPrompter,
        mut on_text: impl FnMut(&str),
    ) -> Result<String, AgentError> {
        self.run_with_events(prompt, max_tool_rounds, approvals, |event| {
            if let AgentEvent::Text(text) = event {
                on_text(text);
            }
        })
        .await
    }

    pub async fn run_with_events(
        &mut self,
        prompt: &str,
        max_tool_rounds: usize,
        approvals: &mut impl ApprovalPrompter,
        mut on_event: impl FnMut(AgentEvent<'_>),
    ) -> Result<String, AgentError> {
        let definitions: Vec<_> = self
            .tools
            .values()
            .map(|(definition, _)| definition.clone())
            .collect();
        let mut conversation = self.conversation.clone();
        conversation.push_user(prompt);
        let structured = self
            .structured
            .map(|mode| StructuredRequest::new(&definitions, mode));
        for round in 0..=max_tool_rounds {
            let calls = if let Some(request) = &structured {
                let step = request.step(&conversation).await?;
                conversation.push_assistant(&step.transcript());
                match step {
                    Step::Answer { text, .. } => {
                        on_event(AgentEvent::Text(&text));
                        self.conversation = conversation;
                        return Ok(text);
                    }
                    Step::Call(call) => vec![call],
                }
            } else {
                let mut turn = stream_turn(&conversation, &definitions, &mut |text| {
                    on_event(AgentEvent::Text(text));
                })
                .await?;
                let calls = std::mem::take(&mut turn.calls);
                let final_text = calls.is_empty().then(|| turn.text.clone());
                conversation.record_turn(turn);
                if let Some(text) = final_text {
                    self.conversation = conversation;
                    return Ok(text);
                }
                calls
            };
            if round == max_tool_rounds {
                return Err(AgentError::StepLimit);
            }

            let pending = "The tool call did not return a result.";
            let slots: Vec<_> = calls
                .iter()
                .map(|call| {
                    if structured.is_some() {
                        conversation.record_observation(call, pending)
                    } else {
                        conversation.record_result(&call.id, pending)
                    }
                })
                .collect();
            self.conversation = conversation;
            for (call, slot) in calls.into_iter().zip(slots) {
                on_event(AgentEvent::ToolStarted(&call));
                let result = self.invoke(&call, approvals).await;
                on_event(AgentEvent::ToolFinished(&call, &result));
                self.conversation
                    .update_result(slot, &call, &result, structured.is_some());
            }
            conversation = self.conversation.clone();
        }
        Err(AgentError::StepLimit)
    }

    async fn invoke(
        &mut self,
        call: &ToolCall,
        approvals: &mut impl ApprovalPrompter,
    ) -> ToolOutput {
        let Some((_, handler)) = self.tools.get(&call.name) else {
            return format!("Unknown tool '{}'.", call.name).into();
        };
        let decision = self.policy.decide(call);
        if decision.outcome == Outcome::Ask {
            match approvals.ask(call, &decision).await {
                ApprovalAnswer::Deny => return "The user denied the tool call.".to_owned().into(),
                ApprovalAnswer::AllowForConversation => self.policy.allow_for_conversation(call),
                ApprovalAnswer::Allow => {}
            }
        }
        handler(call)
            .await
            .unwrap_or_else(|error| format!("Tool failed: {error}").into())
    }
}

async fn stream_turn(
    conversation: &Conversation<'_>,
    tools: &[ToolDefinition],
    on_text: &mut impl FnMut(&str),
) -> Result<Turn, ChatError> {
    let stream = conversation.stream(tools);
    futures_util::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        match event? {
            ChatEvent::TextDelta(text) => on_text(&text),
            ChatEvent::Completed(turn) => return Ok(turn),
        }
    }
    Err(ChatError::Incomplete)
}
