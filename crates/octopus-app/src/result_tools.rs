use crate::mesh::Snapshot;
use octopus_core::{
    agent::{Agent, AgentError},
    approval::{RiskLevel, ToolRisk},
    chat::ToolDefinition,
};
use octopus_mesh::raft::{MAX_RESULT_ENTRY_BYTES, ResultRpc};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, watch},
    time::timeout,
};
use uuid::Uuid;

const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const ENTRY_LIMIT_ERROR: &str = "Result exceeds the 64 KB Raft entry limit.";

pub(crate) type PublishSession = Arc<Mutex<PublishState>>;

pub(crate) struct PublishState {
    startup_id: Uuid,
    client_id: Option<u64>,
    sequence: u64,
    pending: Option<Value>,
}

impl Default for PublishState {
    fn default() -> Self {
        Self {
            startup_id: Uuid::new_v4(),
            client_id: None,
            sequence: 1,
            pending: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResultEndpoint {
    rpc: ResultRpc,
    publisher: PublishSession,
}

impl ResultEndpoint {
    pub(crate) fn new(rpc: ResultRpc, publisher: PublishSession) -> Self {
        Self { rpc, publisher }
    }

    async fn call(&self, topic: &str, payload: Value) -> Result<Value, String> {
        let response = timeout(RPC_TIMEOUT, self.rpc.invoke(topic, payload))
            .await
            .map_err(|_| "NO_QUORUM".to_string())?
            .map_err(|error| error.to_string())?;
        if response.success {
            Ok(response.payload)
        } else {
            Err(response.error.unwrap_or_else(|| "RESULT_UNKNOWN".into()))
        }
    }

    async fn publish(&self, value: Value) -> Result<String, String> {
        let mut session = timeout(RPC_TIMEOUT, self.publisher.lock())
            .await
            .map_err(|_| "A publish is already in progress.".to_string())?;
        if session
            .pending
            .as_ref()
            .is_some_and(|pending| pending != &value)
        {
            return Err(
                "Previous publish result is unknown. Retry with the same resultJson first.".into(),
            );
        }
        let client_id = if let Some(client_id) = session.client_id {
            client_id
        } else {
            let registration = self
                .call(
                    "result.register_client",
                    json!({"startupId": session.startup_id.simple().to_string()}),
                )
                .await?;
            let client_id = registration["clientId"]
                .as_u64()
                .filter(|id| *id > 0)
                .ok_or("Invalid Raft client registration response.")?;
            session.client_id = Some(client_id);
            client_id
        };
        let payload = json!({"clientId": client_id, "sequence": session.sequence, "result": value});
        if payload.to_string().len() > MAX_RESULT_ENTRY_BYTES {
            return Err(ENTRY_LIMIT_ERROR.into());
        }
        let next = session
            .sequence
            .checked_add(1)
            .ok_or("Raft publish sequence is exhausted.")?;
        let retrying = session.pending.is_some();
        // Record the pending value before sending so cancellation also preserves the sequence.
        session.pending = Some(value);
        match self.call("result.publish_latest", payload).await {
            Ok(response)
                if response["success"] == true
                    && response["index"].as_u64().is_some_and(|index| index > 0) =>
            {
                session.sequence = next;
                session.pending = None;
                Ok(response.to_string())
            }
            Err(error) if error == "SESSION_EXPIRED" => {
                *session = PublishState::default();
                Err("RESULT_UNKNOWN: The Raft session expired. Read the latest result before publishing again.".into())
            }
            Err(error) if error == ENTRY_LIMIT_ERROR && !retrying => {
                session.pending = None;
                Err(error)
            }
            other => {
                let reason = other
                    .err()
                    .unwrap_or_else(|| "Invalid Raft publish response.".into());
                Err(format!(
                    "RESULT_UNKNOWN: {reason} Retry with the same resultJson."
                ))
            }
        }
    }

    async fn get_latest(&self) -> Result<String, String> {
        let response = self.call("result.get_latest", json!({})).await?;
        response
            .get("result")
            .map(Value::to_string)
            .ok_or("Invalid Raft result response.".into())
    }
}

pub(crate) fn register(
    agent: &mut Agent<'_>,
    mesh: watch::Receiver<Snapshot>,
) -> Result<(), AgentError> {
    let publish_mesh = mesh.clone();
    agent.add_tool(
        ToolDefinition {
            name: "result_publish_latest".into(),
            description: "Publish a JSON result to the P2P Raft cluster. If the outcome is unknown, retry with the same resultJson.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"resultJson": {"type": "string"}},
                "required": ["resultJson"],
                "additionalProperties": false
            }),
        },
        ToolRisk { level: RiskLevel::Change, outbound: true, policy_driven: false },
        Box::new(move |call| {
            let endpoint = publish_mesh.borrow().results.clone();
            Box::pin(async move {
                let endpoint = endpoint.ok_or("P2P consensus is not available.")?;
                let value = call.arguments.get("resultJson").and_then(Value::as_str)
                    .ok_or("resultJson must be a JSON string.")?;
                let value = serde_json::from_str(value).map_err(|error| format!("Invalid resultJson: {error}"))?;
                endpoint.publish(value).await
            })
        }),
    )?;
    agent.add_tool(
        ToolDefinition {
            name: "result_get_latest".into(),
            description: "Read the latest committed JSON result from the P2P Raft cluster.".into(),
            parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        },
        ToolRisk {
            level: RiskLevel::Read,
            outbound: true,
            policy_driven: false,
        },
        Box::new(move |_| {
            let endpoint = mesh.borrow().results.clone();
            Box::pin(async move {
                endpoint
                    .ok_or("P2P consensus is not available.")?
                    .get_latest()
                    .await
            })
        }),
    )
}
