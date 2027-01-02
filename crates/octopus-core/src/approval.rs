use crate::settings::ApprovalLevel;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    Read,
    Change,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolRisk {
    pub level: RiskLevel,
    pub outbound: bool,
    pub policy_driven: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    AutoApprove,
    Ask,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub allow_for_conversation: bool,
    pub note: Option<String>,
}

impl Decision {
    pub const AUTO: Self = Self {
        outcome: Outcome::AutoApprove,
        allow_for_conversation: false,
        note: None,
    };
    pub const ASK: Self = Self {
        outcome: Outcome::Ask,
        allow_for_conversation: false,
        note: None,
    };
}

pub trait ApprovalRule: Send + Sync {
    fn applies_to(&self, name: &str) -> bool;
    fn decide(&self, call: &ToolCall) -> Decision;
    fn always_asks(&self, _call: &ToolCall) -> bool {
        false
    }
    fn requires_explicit_approval(&self, _call: &ToolCall) -> bool {
        false
    }
}

pub struct ApprovalPolicy {
    level: ApprovalLevel,
    remote_host: Option<String>,
    tools: HashMap<String, ToolRisk>,
    rules: Vec<Box<dyn ApprovalRule>>,
    allowed: HashSet<String>,
}

impl ApprovalPolicy {
    pub fn new(level: ApprovalLevel, remote_host: Option<String>) -> Self {
        Self {
            level,
            remote_host,
            tools: HashMap::new(),
            rules: Vec::new(),
            allowed: HashSet::new(),
        }
    }

    pub fn add_tool(&mut self, name: String, risk: ToolRisk) {
        self.tools.insert(name, risk);
    }

    pub fn add_rule(&mut self, rule: impl ApprovalRule + 'static) {
        self.rules.push(Box::new(rule));
    }

    pub fn decide(&self, call: &ToolCall) -> Decision {
        let rule = self.rules.iter().find(|rule| rule.applies_to(&call.name));
        if let Some(rule) = rule.filter(|rule| rule.requires_explicit_approval(call)) {
            return Decision {
                note: rule.decide(call).note,
                ..Decision::ASK
            };
        }
        if self.level == ApprovalLevel::All {
            return Decision::AUTO;
        }
        if is_document(&call.name)
            && let Some(host) = &self.remote_host
        {
            return remote_read(host, false);
        }
        let Some(risk) = self.tools.get(&call.name) else {
            return Decision::ASK;
        };
        let sensitive = is_sensitive_read(&call.name);
        let always_asks = rule.is_some_and(|rule| rule.always_asks(call));
        if !risk.outbound && !always_asks {
            match self.level {
                ApprovalLevel::Read
                    if risk.level == RiskLevel::Read && !risk.policy_driven && !sensitive =>
                {
                    return Decision::AUTO;
                }
                ApprovalLevel::Local if risk.level <= RiskLevel::Change => return Decision::AUTO,
                _ => {}
            }
        }

        let mut decision = if sensitive {
            self.remote_host
                .as_ref()
                .map_or(Decision::AUTO, |host| remote_read(host, true))
        } else {
            rule.map_or(Decision::ASK, |rule| rule.decide(call))
        };
        if risk.outbound || risk.level >= RiskLevel::Change || always_asks {
            if risk.outbound && decision.note.is_none() {
                decision.note = Some("This request sends its arguments to a network destination. Review the destination and complete arguments.".into());
            }
            return Decision {
                note: decision.note,
                ..Decision::ASK
            };
        }
        if decision.outcome == Outcome::Ask && decision.allow_for_conversation {
            if self.allowed.contains(&call.name) && call.arguments.is_empty() {
                decision.outcome = Outcome::AutoApprove;
            } else {
                decision.allow_for_conversation = call.arguments.is_empty();
            }
        }
        decision
    }

    pub fn allow_for_conversation(&mut self, call: &ToolCall) {
        let decision = self.decide(call);
        if decision.outcome == Outcome::Ask && decision.allow_for_conversation {
            self.allowed.insert(call.name.clone());
        }
    }

    pub fn reset(&mut self) {
        self.allowed.clear();
    }
}

fn remote_read(host: &str, allow_for_conversation: bool) -> Decision {
    Decision {
        outcome: Outcome::Ask,
        allow_for_conversation,
        note: Some(format!("The content will be sent to {host}.")),
    }
}

fn is_document(name: &str) -> bool {
    matches!(
        name,
        "fs_read_document_outline" | "fs_search_document" | "fs_read_document"
    )
}

fn is_sensitive_read(name: &str) -> bool {
    is_document(name)
        || matches!(
            name,
            "fs_read_text"
                | "browser_read"
                | "ui_read_text"
                | "browser_snapshot"
                | "browser_find"
                | "ui_snapshot"
                | "ui_screenshot"
                | "terminal_read"
        )
}
