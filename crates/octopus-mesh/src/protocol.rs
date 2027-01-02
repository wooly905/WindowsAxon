use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

pub fn decode_binary_chunk(bytes: &[u8]) -> Option<(String, i64, &[u8])> {
    let (header, data) = bytes.split_at_checked(24)?;
    let id = Uuid::from_bytes_le(header[..16].try_into().ok()?)
        .simple()
        .to_string();
    let sequence = i64::from_le_bytes(header[16..].try_into().ok()?);
    Some((id, sequence, data))
}

pub fn encode_binary_chunk(id: Uuid, sequence: i64, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24 + data.len());
    bytes.extend(id.to_bytes_le());
    bytes.extend(sequence.to_le_bytes());
    bytes.extend(data);
    bytes
}

pub const REGISTER: &str = "register";
pub const REGISTERED: &str = "registered";
pub const PEERS_UPDATED: &str = "peers_updated";
pub const ERROR: &str = "error";
pub const RPC_REQUEST: &str = "rpc_request";
pub const RPC_RESPONSE: &str = "rpc_response";
pub const MESH_PING: &str = "mesh.ping";
pub const TASK_DISPATCH: &str = "task_dispatch";
pub const TASK_APPROVAL_REQUEST: &str = "task_approval_request";
pub const TASK_APPROVAL_RESPONSE: &str = "task_approval_response";
pub const TASK_COMPLETE: &str = "task_complete";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    pub payload: Value,
}

impl Envelope {
    pub fn new(kind: &str, payload: &impl Serialize) -> serde_json::Result<Self> {
        Ok(Self {
            kind: kind.into(),
            payload: serde_json::to_value(payload)?,
        })
    }

    pub fn decode<T: DeserializeOwned>(self) -> serde_json::Result<T> {
        serde_json::from_value(self.payload)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub services: Vec<String>,
    pub tools: Option<Vec<String>>,
    pub skills: Option<Vec<String>>,
    pub os_description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    pub node_id: String,
    pub display_name: String,
    pub capabilities: Capabilities,
    pub online_since_utc: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Register {
    pub node_name: String,
    pub node_id: Option<String>,
    pub capabilities: Option<Capabilities>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registered {
    pub node_name: String,
    #[serde(flatten)]
    pub presence: Presence,
    pub features: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    pub peers: Vec<String>,
    pub peer_infos: Option<Vec<PeerInfo>>,
    pub known_nodes: Option<Vec<String>>,
    pub expired_nodes: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HubRejection {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub correlation_id: String,
    pub caller_node: String,
    pub target_node: String,
    pub topic: String,
    pub payload: Value,
    pub trace_id: String,
    pub hop_count: i32,
}

impl RpcRequest {
    pub fn ping_reply(&self, name: &str) -> Option<RpcResponse> {
        if !self.topic.eq_ignore_ascii_case(MESH_PING) {
            return None;
        }
        let success = self.target_node.eq_ignore_ascii_case(name);
        Some(RpcResponse {
            correlation_id: self.correlation_id.clone(),
            success,
            payload: if success {
                serde_json::json!({ "nodeName": name })
            } else {
                Value::Null
            },
            error: (!success).then(|| "Mesh RPC is unavailable.".into()),
            is_transient: false,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub correlation_id: String,
    pub success: bool,
    pub payload: Value,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_transient: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDispatch {
    pub task_id: String,
    pub caller_node: String,
    pub target_node: String,
    pub prompt: String,
    pub conversation_id: String,
    #[serde(default)]
    pub force_new_request: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteApprovalAnswer {
    Deny,
    Allow,
    AllowForConversation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskApprovalRequest {
    pub task_id: String,
    pub approval_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub note: Option<String>,
    pub allow_for_conversation: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskApprovalResponse {
    pub task_id: String,
    pub approval_id: String,
    pub answer: RemoteApprovalAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteRunStatus {
    Answered,
    AskedUser,
    Cancelled,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskComplete {
    pub task_id: String,
    pub status: RemoteRunStatus,
    pub text: String,
    pub steps: i32,
}
