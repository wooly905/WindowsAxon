use crate::mesh::{OnlinePeer, Snapshot};
use octopus_core::{
    agent::{Agent, AgentError},
    approval::{RiskLevel, ToolRisk},
    chat::ToolDefinition,
};
use octopus_mesh::{
    file_transfer::{FILE_SEGMENTS, P2pTransfer, artifact, send_file_to, send_segmented_file_to},
    peer::PeerDialer,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::sync::watch;

pub(crate) mod hub;
pub(crate) mod lanes;

#[derive(Clone)]
pub(crate) enum FileTransport {
    Hub(hub::HubFiles),
    Peer(PeerDialer),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendArgs {
    target_node: String,
    source_path: PathBuf,
    destination_path: Option<String>,
}

async fn send(mesh: Snapshot, args: SendArgs) -> Result<String, String> {
    if !args.source_path.is_absolute() {
        return Err("sourcePath must be an absolute file path.".into());
    }
    let destination = args
        .destination_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    if destination.is_some_and(|path| !Path::new(path).is_absolute()) {
        return Err("destinationPath must be an absolute folder path.".into());
    }
    let transport = mesh
        .files
        .as_ref()
        .ok_or("Mesh file transfer is not connected.")?;
    let caller = mesh
        .local_node
        .as_deref()
        .ok_or("Mesh file transfer is not connected.")?;
    let peer = resolve_peer(&mesh, &args.target_node)?;
    let receipt = match transport {
        FileTransport::Hub(hub) => {
            if peer
                .services
                .iter()
                .any(|service| service.eq_ignore_ascii_case(FILE_SEGMENTS))
            {
                let binary = peer
                    .services
                    .iter()
                    .any(|service| service.eq_ignore_ascii_case("mesh.binary-streams"));
                send_segmented_file_to(
                    &mut hub.segmented(binary),
                    caller,
                    &peer.display_name,
                    &args.source_path,
                    destination,
                )
                .await
            } else {
                send_file_to(
                    &mut hub.outbound(),
                    caller,
                    &peer.display_name,
                    &args.source_path,
                    destination,
                )
                .await
            }
        }
        FileTransport::Peer(dialer) => {
            let target = peer.node_id.as_deref().unwrap_or(&peer.display_name);
            if peer
                .services
                .iter()
                .any(|service| service.eq_ignore_ascii_case(FILE_SEGMENTS))
            {
                return send_segmented_file_to(
                    &mut P2pTransfer::dial(dialer.clone(), target),
                    caller,
                    &peer.display_name,
                    &args.source_path,
                    destination,
                )
                .await
                .map_err(|error| error.to_string())
                .and_then(|receipt| {
                    serde_json::to_string(&receipt).map_err(|error| error.to_string())
                });
            }
            let mut channel = dialer
                .connect(target)
                .await
                .map_err(|error| error.to_string())?;
            send_file_to(
                &mut channel,
                caller,
                &peer.display_name,
                &args.source_path,
                destination,
            )
            .await
        }
    }
    .map_err(|error| error.to_string())?;
    serde_json::to_string(&receipt).map_err(|error| error.to_string())
}

pub(crate) fn resolve_peer<'a>(mesh: &'a Snapshot, target: &str) -> Result<&'a OnlinePeer, String> {
    let target = target.trim().trim_start_matches('@');
    if target.is_empty() {
        return Err("Enter a target node.".into());
    }
    let mut peers = mesh.peers.iter().filter(|peer| {
        !peer.is_self
            && (peer.display_name.eq_ignore_ascii_case(target)
                || peer.node_id.as_deref() == Some(target))
    });
    let peer = peers.next().ok_or("The destination peer is not online.")?;
    if peers.next().is_some() {
        return Err("Multiple peers have this name. Use the instance ID.".into());
    }
    Ok(peer)
}

pub(crate) fn register(
    agent: &mut Agent<'_>,
    mesh: watch::Receiver<Snapshot>,
    inbox: PathBuf,
) -> Result<(), AgentError> {
    let snapshot = mesh.clone();
    agent.add_tool(
        ToolDefinition {
            name: "mesh_send_file".into(),
            description: "Send a local file to an online Mesh peer. Omit destinationPath to use the peer's receive folder.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "targetNode": {"type": "string", "description": "Online peer name or instance ID"},
                    "sourcePath": {"type": "string", "description": "Absolute path of the local file"},
                    "destinationPath": {"type": ["string", "null"], "description": "Optional absolute folder on the receiving node"}
                },
                "required": ["targetNode", "sourcePath"],
                "additionalProperties": false
            }),
        },
        ToolRisk { level: RiskLevel::Change, outbound: true, policy_driven: false },
        Box::new(move |call| {
            let snapshot = snapshot.borrow().clone();
            Box::pin(async move {
                let args = serde_json::from_value(Value::Object(call.arguments.clone()))
                    .map_err(|error| error.to_string())?;
                send(snapshot, args).await
            })
        }),
    )?;
    register_artifacts(agent, mesh, inbox)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Publish {
    source_path: PathBuf,
    file_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fetch {
    handle_uri: String,
    destination_path: Option<PathBuf>,
}

fn register_artifacts(
    agent: &mut Agent<'_>,
    mesh: watch::Receiver<Snapshot>,
    inbox: PathBuf,
) -> Result<(), AgentError> {
    let store = artifact::Store::for_inbox(&inbox);
    let snapshot = mesh.clone();
    agent.add_tool(
        ToolDefinition {
            name: "mesh_artifact_publish".into(),
            description: "Publish a local file for 72 hours and return an artifact:// handle.".into(),
            parameters: json!({"type": "object", "properties": {"sourcePath": {"type": "string"},
                "fileName": {"type": ["string", "null"]}}, "required": ["sourcePath"], "additionalProperties": false}),
        },
        ToolRisk { level: RiskLevel::Change, outbound: false, policy_driven: false },
        Box::new(move |call| {
            let mesh = snapshot.borrow().clone();
            let store = store.clone();
            Box::pin(async move {
                let args: Publish = serde_json::from_value(Value::Object(call.arguments.clone())).map_err(|error| error.to_string())?;
                let node = mesh.local_node.filter(|_| mesh.connected).ok_or("Mesh is not connected.")?;
                let metadata = store.publish(&args.source_path, args.file_name.as_deref()).await.map_err(|error| error.to_string())?;
                Ok(json!({"handle": artifact::format_handle(&node, &metadata.artifact_id)}).to_string())
            })
        }),
    )?;
    agent.add_tool(
        ToolDefinition {
            name: "mesh_artifact_fetch".into(),
            description: "Download an artifact:// handle from an online Mesh peer.".into(),
            parameters: json!({"type": "object", "properties": {"handleUri": {"type": "string"},
                "destinationPath": {"type": ["string", "null"]}}, "required": ["handleUri"], "additionalProperties": false}),
        },
        ToolRisk { level: RiskLevel::Change, outbound: true, policy_driven: false },
        Box::new(move |call| {
            let mesh = mesh.borrow().clone();
            let inbox = inbox.clone();
            Box::pin(async move {
                let args: Fetch = serde_json::from_value(Value::Object(call.arguments.clone())).map_err(|error| error.to_string())?;
                let (node, id) = artifact::parse_handle(&args.handle_uri).map_err(|error| error.to_string())?;
                let peer = resolve_peer(&mesh, &node)?;
                let caller = mesh.local_node.as_deref().ok_or("Mesh is not connected.")?;
                let path = args.destination_path.unwrap_or_else(|| inbox.join(format!("artifact-{}.bin", uuid::Uuid::new_v4().simple())));
                let metadata = match mesh.files.as_ref().ok_or("Mesh is not connected.")? {
                    FileTransport::Hub(hub) => artifact::fetch(&mut hub.outbound(), caller, &peer.display_name, &id, &path).await,
                    FileTransport::Peer(peer_dialer) => {
                        let mut channel = peer_dialer.connect(peer.node_id.as_deref().unwrap_or(&peer.display_name)).await.map_err(|error| error.to_string())?;
                        artifact::fetch(&mut channel, caller, &peer.display_name, &id, &path).await
                    }
                }.map_err(|error| error.to_string())?;
                Ok(json!({"artifactId": metadata.artifact_id, "fileName": metadata.file_name,
                    "sizeBytes": metadata.size_bytes, "sha256": metadata.sha256, "savedPath": path}).to_string())
            })
        }),
    )
}
