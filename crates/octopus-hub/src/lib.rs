use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use octopus_mesh::protocol::{Envelope, Register};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;
mod files;
mod presence;
use presence::Presence;

const MAX_MESSAGE: usize = 4 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(45);

pub fn router(token: Option<String>) -> Router {
    serve_router(token, Mesh::default(), None)
}

pub fn persistent_router(
    token: Option<String>,
    path: std::path::PathBuf,
) -> std::io::Result<Router> {
    let files = path.with_file_name("files");
    persistent_router_with_files(token, path, Some(files))
}

pub fn persistent_router_with_files(
    token: Option<String>,
    path: std::path::PathBuf,
    files: Option<std::path::PathBuf>,
) -> std::io::Result<Router> {
    Ok(persistent_routers(token, path, files)?.0)
}

pub fn persistent_routers(
    token: Option<String>,
    path: std::path::PathBuf,
    files: Option<std::path::PathBuf>,
) -> std::io::Result<(Router, Router)> {
    let mut mesh = Mesh {
        known: Presence::load(path)?,
        ..Mesh::default()
    };
    mesh.known.prune(jiff::Timestamp::now());
    mesh.known.save()?;
    let files = if token.as_ref().is_some_and(|token| !token.trim().is_empty()) {
        files.map(files::Store::new).transpose()?
    } else {
        None
    };
    Ok(routers(token, mesh, files))
}

fn serve_router(token: Option<String>, mesh: Mesh, files: Option<files::Store>) -> Router {
    routers(token, mesh, files).0
}

fn routers(token: Option<String>, mesh: Mesh, files: Option<files::Store>) -> (Router, Router) {
    let hub = Hub {
        token: token
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .map(Arc::from),
        state: Arc::new(Mutex::new(mesh)),
        files,
    };
    let main = Router::new()
        .route("/health", get(health))
        .route("/version", get(version))
        .route("/ws", get(upgrade))
        .route("/admin", get(admin))
        .route("/admin.js", get(admin_script))
        .route("/api/nodes", get(nodes))
        .route("/api/files", get(files::list).put(files::upload))
        .route(
            "/api/files/{id}",
            get(files::download).delete(files::delete),
        )
        .with_state(hub.clone());
    let admin = Router::new()
        .route("/", get(admin))
        .route("/admin.js", get(admin_script))
        .route("/api/nodes", get(nodes))
        .route("/api/files", get(files::list))
        .with_state(hub);
    (main, admin)
}

async fn admin() -> impl IntoResponse {
    (
        [(
            "content-security-policy",
            "default-src 'none'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'",
        )],
        axum::response::Html(include_str!("admin.html")),
    )
}

async fn admin_script() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8")],
        include_str!("admin.js"),
    )
}

async fn nodes(State(hub): State<Hub>) -> Json<Value> {
    let mesh = hub.state.lock().unwrap();
    let nodes: Vec<_> = mesh
        .peers
        .values()
        .map(|peer| {
            json!({
                "name": peer.name, "onlineSinceUtc": peer.info["onlineSinceUtc"],
                "osDescription": peer.info["capabilities"]["osDescription"],
            })
        })
        .collect();
    Json(
        json!({"serverTimeUtc": jiff::Timestamp::now(), "count": nodes.len(), "nodes": nodes,
        "autoUpdate": {"status": "off", "reason": "disabled"}}),
    )
}

#[derive(Clone)]
struct Hub {
    token: Option<Arc<str>>,
    state: Arc<Mutex<Mesh>>,
    files: Option<files::Store>,
}

impl Hub {
    fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|header| header.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
            .is_some_and(|(_, token)| {
                bool::from(token.trim().as_bytes().ct_eq(expected.as_bytes()))
            })
    }
}

#[derive(Default)]
struct Mesh {
    peers: BTreeMap<String, Peer>,
    known: Presence,
    routes: HashMap<(RouteKind, String), Route>,
}

struct Peer {
    session: Uuid,
    name: String,
    info: Value,
    primary: Connection,
    lanes: BTreeMap<u8, Connection>,
}

#[derive(Clone)]
struct Connection {
    id: Uuid,
    outgoing: mpsc::Sender<Outbound>,
    disconnect: watch::Sender<bool>,
}

struct Outbound {
    message: Message,
    close: Option<CloseDelivery>,
}

#[derive(Clone)]
struct CloseDelivery {
    stream: String,
    generation: Uuid,
    caller: bool,
}

type Delivery = (mpsc::Sender<Outbound>, Outbound);

#[derive(Default)]
struct StreamDirection {
    path: Option<(Uuid, Connection)>,
    closing: bool,
    enqueued: bool,
    delivered: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RouteKind {
    Task,
    Rpc,
    Stream,
}

struct Route {
    generation: Uuid,
    caller: String,
    target: String,
    accepted: bool,
    directions: [StreamDirection; 2],
}

impl Route {
    fn direction(&mut self, caller: bool) -> &mut StreamDirection {
        &mut self.directions[usize::from(!caller)]
    }
}

async fn health(State(hub): State<Hub>) -> Json<Value> {
    let mesh = hub.state.lock().unwrap();
    Json(
        json!({"status":"ok","onlineNodes":mesh.names(),"autoUpdate":{"status":"off","reason":"disabled"}}),
    )
}

async fn version() -> Json<Value> {
    Json(json!({"version":env!("CARGO_PKG_VERSION")}))
}

async fn upgrade(State(hub): State<Hub>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if !hub.authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| session(hub, socket))
}

async fn session(hub: Hub, mut socket: WebSocket) {
    let first = tokio::time::timeout(Duration::from_secs(15), socket.recv()).await;
    let first = match first {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<Envelope>(&text).ok(),
        _ => None,
    };
    let (outgoing, mut pending) = mpsc::channel(32);
    let (disconnect, mut disconnected) = watch::channel(false);
    let session = Uuid::new_v4();
    let connection = Connection {
        id: session,
        outgoing,
        disconnect,
    };
    let (key, lane) = {
        let mut mesh = hub.state.lock().unwrap();
        mesh.handshake(first, connection)
    };
    let key = match key {
        Ok(key) => key,
        Err((code, message)) => {
            reject(&mut socket, code, message).await;
            return;
        }
    };
    let (mut sink, mut incoming) = socket.split();
    let writer = async {
        while let Some(frame) = pending.recv().await {
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, sink.send(frame.message)).await,
                Ok(Ok(()))
            ) {
                break;
            }
            if let Some(close) = frame.close {
                hub.state.lock().unwrap().mark_close(&close, true);
            }
        }
    };
    let reader = async {
        loop {
            let delivery = match incoming.next().await {
                Some(Ok(Message::Text(text))) => {
                    let Ok(envelope) = serde_json::from_str::<Envelope>(&text) else {
                        break;
                    };
                    hub.state
                        .lock()
                        .unwrap()
                        .route(&key, lane, session, envelope)
                }
                Some(Ok(Message::Binary(bytes))) => hub
                    .state
                    .lock()
                    .unwrap()
                    .route_binary(&key, lane, session, bytes),
                Some(Ok(Message::Pong(_) | Message::Ping(_))) => continue,
                _ => break,
            };
            if let Some((destination, frame)) = delivery {
                let Ok(Ok(permit)) =
                    tokio::time::timeout(WRITE_TIMEOUT, destination.reserve()).await
                else {
                    break;
                };
                if let Some(close) = &frame.close {
                    hub.state.lock().unwrap().mark_close(close, false);
                }
                permit.send(frame);
            }
        }
    };
    tokio::select! {
        _ = disconnected.changed() => {}
        _ = reader => {}
        _ = writer => {}
    }
    let mut mesh = hub.state.lock().unwrap();
    if lane == 0 {
        mesh.remove(&key, session);
    } else {
        if let Some(peer) = mesh.peers.get_mut(&key)
            && peer
                .lanes
                .get(&lane)
                .is_some_and(|current| current.id == session)
        {
            peer.lanes.remove(&lane);
        }
        mesh.remove_lane(session);
    }
}

async fn reject(socket: &mut WebSocket, code: &str, message: &str) {
    let text = json!({"type":"error","payload":{"code":code,"message":message}}).to_string();
    let _ = tokio::time::timeout(WRITE_TIMEOUT, socket.send(Message::Text(text.into()))).await;
}

impl Mesh {
    fn handshake(
        &mut self,
        first: Option<Envelope>,
        connection: Connection,
    ) -> (Result<String, (&'static str, &'static str)>, u8) {
        if let Some(first) = first {
            if first.kind == "lane_attach" {
                let lane = first.payload["lane"]
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok());
                let key = first.payload["nodeName"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase();
                if let Some(lane) = lane.filter(|lane| (1..=8).contains(lane))
                    && let Some(peer) = self.peers.get_mut(&key)
                    && first.payload["nodeId"] == peer.info["nodeId"]
                {
                    let frame = Outbound {
                        message: text_frame("lane_attached", json!({})),
                        close: None,
                    };
                    let _ = connection.outgoing.try_send(frame);
                    let old = peer.lanes.insert(lane, connection);
                    if let Some(old) = old {
                        let _ = old.disconnect.send(true);
                        self.remove_lane(old.id);
                    }
                    return (Ok(key), lane);
                }
                return (
                    Err(("invalid_lane", "Lane must belong to a registered node.")),
                    0,
                );
            }
            if first.kind == "register"
                && let Ok(registration) = first.decode::<Register>()
                && !registration.node_name.trim().is_empty()
            {
                let name = registration.node_name.trim().to_owned();
                let key = name.to_lowercase();
                return if self.register(&key, name, registration, connection) {
                    (Ok(key), 0)
                } else {
                    (
                        Err(("duplicate_node", "Node name is already connected.")),
                        0,
                    )
                };
            }
        }
        (
            Err((
                "invalid_register",
                "First message must be a valid register payload.",
            )),
            0,
        )
    }

    fn names(&self) -> Vec<&str> {
        self.peers.values().map(|peer| peer.name.as_str()).collect()
    }

    fn presence(&self) -> Value {
        json!({
            "peers":self.names(),
            "peerInfos":self.peers.values().map(|peer| &peer.info).collect::<Vec<_>>(),
            "knownNodes":self.known.names().collect::<Vec<_>>(),
            "expiredNodes":self.known.expired().collect::<Vec<_>>()
        })
    }

    fn register(
        &mut self,
        key: &str,
        name: String,
        registration: Register,
        connection: Connection,
    ) -> bool {
        if self.peers.contains_key(key) {
            return false;
        }
        let session = connection.id;
        let node_id = registration
            .node_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| format!("legacy-{}", session.simple()));
        let capabilities = registration
            .capabilities
            .and_then(|caps| serde_json::to_value(caps).ok())
            .unwrap_or_else(|| json!({"services":["agent.task"]}));
        let now = jiff::Timestamp::now();
        let info = json!({"nodeId":node_id,"displayName":name,"capabilities":capabilities,"onlineSinceUtc":now});
        self.known.touch(&name, now);
        for peer in self.peers.values() {
            self.known.touch(&peer.name, now);
        }
        self.known.prune(now);
        self.save_presence();
        self.peers.insert(
            key.into(),
            Peer {
                session,
                name: name.clone(),
                info,
                primary: connection,
                lanes: BTreeMap::new(),
            },
        );
        let mut payload = self.presence();
        payload["nodeName"] = json!(name);
        payload["features"] = json!(["stream-lanes"]);
        self.send(key, "registered", payload);
        self.publish_presence(Some(key));
        true
    }

    fn send(&self, key: &str, kind: &str, payload: Value) {
        self.forward(
            key,
            &Envelope {
                kind: kind.into(),
                payload,
            },
        );
    }

    fn forward(&self, key: &str, envelope: &Envelope) {
        if let Some(peer) = self.peers.get(key)
            && peer
                .primary
                .outgoing
                .try_send(Outbound {
                    message: serialize_frame(envelope),
                    close: None,
                })
                .is_err()
        {
            let _ = peer.primary.disconnect.send(true);
        }
    }

    fn publish_presence(&self, exclude: Option<&str>) {
        let presence = self.presence();
        for key in self
            .peers
            .keys()
            .filter(|key| Some(key.as_str()) != exclude)
        {
            self.send(key, "peers_updated", presence.clone());
        }
    }

    fn remove(&mut self, key: &str, session: Uuid) {
        if self
            .peers
            .get(key)
            .is_none_or(|peer| peer.session != session)
        {
            return;
        }
        if let Some(peer) = self.peers.remove(key) {
            self.known.touch(&peer.name, jiff::Timestamp::now());
            self.save_presence();
            for lane in peer.lanes.values() {
                let _ = lane.disconnect.send(true);
            }
        }
        let mut lost = Vec::new();
        self.routes.retain(|id, route| {
            if route.caller == key || route.target == key {
                lost.push((
                    id.clone(),
                    if route.caller == key {
                        route.target.clone()
                    } else {
                        route.caller.clone()
                    },
                    route.caller == key,
                ));
                false
            } else {
                true
            }
        });
        for ((kind, id), other, caller_left) in lost {
            if kind == RouteKind::Stream {
                self.send(&other, "stream_close", json!({"streamId":id,"success":false,"metadata":{},"error":"Peer disconnected."}));
            } else if caller_left {
                let (kind, payload) = if kind == RouteKind::Task {
                    ("task_cancel", json!({"taskId":id}))
                } else {
                    ("rpc_cancel", json!({"correlationId":id}))
                };
                self.send(&other, kind, payload);
            } else {
                self.fail(&other, kind, &id, "Peer disconnected.", true);
            }
        }
        self.publish_presence(None);
    }

    fn save_presence(&mut self) {
        if let Err(error) = self.known.save() {
            eprintln!("Could not save known nodes: {error}");
        }
    }

    fn fail(&self, peer: &str, kind: RouteKind, id: &str, error: &str, transient: bool) {
        let (kind, payload) = match kind {
            RouteKind::Task => (
                "task_complete",
                json!({"taskId":id,"status":"Failed","text":error,"steps":0}),
            ),
            RouteKind::Rpc => (
                "rpc_response",
                json!({"correlationId":id,"success":false,"payload":{},"error":error,"isTransient":transient}),
            ),
            RouteKind::Stream => (
                "stream_accept",
                json!({"streamId":id,"accepted":false,"metadata":{},"error":error}),
            ),
        };
        self.send(peer, kind, payload);
    }

    fn route(
        &mut self,
        sender: &str,
        lane: u8,
        session: Uuid,
        mut envelope: Envelope,
    ) -> Option<Delivery> {
        if !self.is_current(sender, lane, session) {
            return None;
        }
        if envelope.kind == "stream_close" {
            return self.close_stream(sender, session, envelope);
        }
        if lane != 0 {
            return None;
        }
        let kind = match envelope.kind.split_once('_').map(|(prefix, _)| prefix) {
            Some("task") => RouteKind::Task,
            Some("rpc") => RouteKind::Rpc,
            Some("stream") => RouteKind::Stream,
            _ if envelope.kind == "broadcast" => {
                if !valid_hops(&envelope.payload) || !envelope.payload.is_object() {
                    return None;
                }
                envelope.payload["callerNode"] = json!(self.peers[sender].name);
                for key in self.peers.keys().filter(|key| key.as_str() != sender) {
                    self.forward(key, &envelope);
                }
                return None;
            }
            _ => return None,
        };
        let id_field = match kind {
            RouteKind::Task => "taskId",
            RouteKind::Rpc => "correlationId",
            RouteKind::Stream => "streamId",
        };
        let id = envelope.payload[id_field]
            .as_str()
            .filter(|id| !id.is_empty())?;
        let key = (kind, id.to_owned());
        if matches!(
            envelope.kind.as_str(),
            "task_dispatch" | "rpc_request" | "stream_open"
        ) {
            let target = envelope.payload["targetNode"].as_str()?;
            let target = target.to_lowercase();
            if kind != RouteKind::Task && !valid_hops(&envelope.payload) {
                self.fail(sender, kind, id, "Mesh hop limit (5) exceeded.", false);
                return None;
            }
            let Some(peer) = self.peers.get(&target) else {
                self.fail(sender, kind, id, "Peer is not online.", true);
                return None;
            };
            if target == sender || self.routes.contains_key(&key) {
                return None;
            }
            envelope.payload["callerNode"] = json!(self.peers[sender].name);
            envelope.payload["targetNode"] = json!(peer.name);
            self.routes.insert(
                key,
                Route {
                    generation: Uuid::new_v4(),
                    caller: sender.into(),
                    target: target.clone(),
                    accepted: false,
                    directions: Default::default(),
                },
            );
            return self.delivery(&target, &envelope);
        }
        let route = self.routes.get_mut(&key)?;
        let caller = route.caller == sender;
        let target = route.target == sender;
        let complete = match envelope.kind.as_str() {
            "task_cancel" | "task_approval_response" | "rpc_cancel" if caller => false,
            "task_tool_started" | "task_approval_request" | "rpc_event" if target => false,
            "task_complete" | "rpc_response" if target => true,
            "stream_accept" if target && !route.accepted => {
                let accepted = envelope.payload["accepted"].as_bool()?;
                route.accepted = accepted;
                !accepted
            }
            "stream_chunk"
                if route.accepted
                    && (caller || target)
                    && !route.direction(caller).closing
                    && route.direction(caller).path.is_none() =>
            {
                false
            }
            _ => return None,
        };
        let recipient = if caller {
            route.target.clone()
        } else {
            route.caller.clone()
        };
        if complete {
            self.routes.remove(&key);
        }
        self.delivery(&recipient, &envelope)
    }

    fn delivery(&self, recipient: &str, envelope: &Envelope) -> Option<Delivery> {
        let peer = self.peers.get(recipient)?;
        Some((
            peer.primary.outgoing.clone(),
            Outbound {
                message: serialize_frame(envelope),
                close: None,
            },
        ))
    }

    fn is_current(&self, sender: &str, lane: u8, session: Uuid) -> bool {
        self.peers.get(sender).is_some_and(|peer| {
            if lane == 0 {
                peer.session == session
            } else {
                peer.lanes.get(&lane).is_some_and(|lane| lane.id == session)
            }
        })
    }

    fn route_binary(
        &mut self,
        sender: &str,
        lane: u8,
        session: Uuid,
        bytes: axum::body::Bytes,
    ) -> Option<Delivery> {
        if !self.is_current(sender, lane, session) {
            return None;
        }
        let (stream, _, _) = octopus_mesh::protocol::decode_binary_chunk(&bytes)?;
        let route = self.routes.get_mut(&(RouteKind::Stream, stream))?;
        if !route.accepted {
            return None;
        }
        let caller = route.caller == sender;
        let recipient = if caller {
            &route.target
        } else if route.target == sender {
            &route.caller
        } else {
            return None;
        };
        let peer = self.peers.get(recipient)?;
        let candidate = peer.lanes.get(&lane).unwrap_or(&peer.primary);
        let direction = route.direction(caller);
        if direction.closing {
            return None;
        }
        let (source, target) = direction
            .path
            .get_or_insert_with(|| (session, candidate.clone()));
        if *source != session {
            return None;
        }
        Some((
            target.outgoing.clone(),
            Outbound {
                message: Message::Binary(bytes),
                close: None,
            },
        ))
    }

    fn close_stream(
        &mut self,
        sender: &str,
        session: Uuid,
        envelope: Envelope,
    ) -> Option<Delivery> {
        let id = envelope.payload["streamId"].as_str()?.to_owned();
        let key = (RouteKind::Stream, id.clone());
        let route = self.routes.get_mut(&key)?;
        let caller = route.caller == sender;
        let recipient = if caller {
            &route.target
        } else if route.target == sender {
            &route.caller
        } else {
            return None;
        };
        let peer = self.peers.get(recipient)?;
        if !envelope.payload["success"].as_bool()? {
            let outgoing = peer.primary.outgoing.clone();
            self.routes.remove(&key);
            return Some((
                outgoing,
                Outbound {
                    message: serialize_frame(&envelope),
                    close: None,
                },
            ));
        }
        let generation = route.generation;
        let direction = route.direction(caller);
        if direction.closing
            || direction
                .path
                .as_ref()
                .is_some_and(|(source, _)| *source != session)
        {
            return None;
        }
        direction.closing = true;
        let (_, destination) = direction
            .path
            .get_or_insert_with(|| (session, peer.primary.clone()));
        let close = CloseDelivery {
            stream: id,
            generation,
            caller,
        };
        Some((
            destination.outgoing.clone(),
            Outbound {
                message: serialize_frame(&envelope),
                close: Some(close),
            },
        ))
    }

    fn mark_close(&mut self, close: &CloseDelivery, delivered: bool) {
        let key = (RouteKind::Stream, close.stream.clone());
        if let Some(route) = self
            .routes
            .get_mut(&key)
            .filter(|route| route.generation == close.generation)
        {
            let direction = route.direction(close.caller);
            direction.enqueued = true;
            direction.delivered |= delivered;
            if route.directions.iter().all(|direction| direction.delivered) {
                self.routes.remove(&key);
            }
        }
    }

    fn remove_lane(&mut self, session: Uuid) {
        let mut failures = Vec::new();
        self.routes.retain(|(_, id), route| {
            let lost = route.directions.iter().any(|direction| {
                direction
                    .path
                    .as_ref()
                    .is_some_and(|(source, destination)| {
                        (*source == session && !direction.enqueued)
                            || (destination.id == session && !direction.delivered)
                    })
            });
            if lost {
                failures.push((id.clone(), route.caller.clone(), route.target.clone()));
            }
            !lost
        });
        for (id, caller, target) in failures {
            for peer in [&caller, &target] {
                self.send(peer, "stream_close", json!({"streamId":id,"success":false,"metadata":{},"error":"Stream data connection closed."}));
            }
        }
    }
}

fn serialize_frame(envelope: &Envelope) -> Message {
    Message::Text(
        serde_json::to_string(envelope)
            .expect("serializable envelope")
            .into(),
    )
}

fn text_frame(kind: &str, payload: Value) -> Message {
    serialize_frame(&Envelope {
        kind: kind.into(),
        payload,
    })
}

fn valid_hops(payload: &Value) -> bool {
    payload
        .get("hopCount")
        .is_none_or(|value| value.as_i64().is_some_and(|hops| (0..=5).contains(&hops)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_requires_the_target_and_leaves_the_route_intact_on_rejection() {
        let mut mesh = Mesh::default();
        let mut receivers = Vec::new();
        for name in ["caller", "target", "other"] {
            let (send, receive) = mpsc::channel(16);
            let (disconnect, _) = watch::channel(false);
            let registration = Register {
                node_name: name.into(),
                node_id: None,
                capabilities: None,
            };
            assert!(mesh.register(
                name,
                name.into(),
                registration,
                Connection {
                    id: Uuid::new_v4(),
                    outgoing: send,
                    disconnect
                }
            ));
            receivers.push(receive);
        }
        let request = Envelope::new(
            "rpc_request",
            &json!({
                "correlationId":"test","callerNode":"caller","targetNode":"target","topic":"echo",
                "payload":{},"traceId":"trace","hopCount":1
            }),
        )
        .unwrap();
        let caller = mesh.peers["caller"].session;
        let target = mesh.peers["target"].session;
        let other = mesh.peers["other"].session;
        assert!(mesh.route("caller", 0, caller, request).is_some());
        let result = json!({"correlationId":"test","success":true,"payload":{}});
        assert!(
            mesh.route(
                "other",
                0,
                other,
                Envelope::new("rpc_response", &result).unwrap()
            )
            .is_none()
        );
        assert!(
            mesh.route(
                "target",
                0,
                target,
                Envelope::new("rpc_response", &result).unwrap()
            )
            .is_some()
        );
        assert!(mesh.routes.is_empty());
    }
}
