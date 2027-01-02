use crate::{
    mesh_files::{
        FileTransport,
        hub::{Delivery, HubFiles, Opened},
        lanes::{self, Lanes},
    },
    mesh_jobs::{self, Jobs},
    result_tools::{PublishSession, ResultEndpoint},
};
use octopus_core::{settings::SecretStore, windows_credentials::WindowsCredentialStore};
use octopus_mesh::{
    central::{Frame, HubConnection},
    file_transfer::{
        FILE_SEGMENTS, FILE_TRANSFER, P2pTransfers, artifact, inbox_stream, receive_inbox_stream,
    },
    peer::{DISCOVERY_PORT, DiscoveredPeer, PairKey, PeerChannel, PeerNode},
    protocol::{
        Capabilities, Envelope, MESH_PING, PEERS_UPDATED, Presence, RPC_REQUEST, RPC_RESPONSE,
        Register, RpcRequest, RpcResponse,
    },
    raft::{CommittedResult, Membership, Node, Role, View, Voter},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::State;
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep, timeout, timeout_at},
};
use url::Url;
use uuid::Uuid;

const RETRY: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, PartialEq, Eq)]
pub enum Config {
    Disabled,
    Hub {
        name: String,
        url: Url,
        token: Option<String>,
    },
    Peer {
        name: String,
        pair_key: String,
        consensus: Option<Membership>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConsensusSettings {
    cluster_id: String,
    voter_id: String,
    voters: Vec<String>,
}

impl Config {
    pub fn parse(mesh: &Map<String, Value>) -> Result<Self, String> {
        let name = field(mesh, "NodeName")?
            .map(str::to_owned)
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .unwrap_or_else(|| "WindowsAxon".into());
        let mode = match mesh.get("Mode") {
            None | Some(Value::Null)
                if mesh.get("Enabled").and_then(Value::as_bool) == Some(true) =>
            {
                1
            }
            None | Some(Value::Null) => 0,
            Some(Value::Number(value)) => value.as_u64().unwrap_or(u64::MAX),
            Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
                "disabled" | "0" => 0,
                "centralserver" | "1" => 1,
                "peertopeer" | "2" => 2,
                _ => u64::MAX,
            },
            _ => u64::MAX,
        };
        let consensus = mesh.get("Consensus").filter(|value| !value.is_null());
        if mode != 2 && consensus.is_some() {
            return Err("Raft voting requires Peer-to-Peer mode.".into());
        }
        match mode {
            0 => Ok(Self::Disabled),
            1 => {
                let url = field(mesh, "HubUrl")?
                    .and_then(|text| Url::parse(text).ok())
                    .filter(|url| {
                        matches!(url.scheme(), "ws" | "wss")
                            && url.host().is_some()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.fragment().is_none()
                    })
                    .ok_or("Enter a ws:// or wss:// Hub URL without embedded credentials or a fragment.")?;
                Ok(Self::Hub {
                    name,
                    url,
                    token: credential(mesh, "Token")?,
                })
            }
            2 => Ok(Self::Peer {
                name,
                pair_key: credential(mesh, "PairKey")?
                    .ok_or("Enter a pair key for Peer-to-Peer mode.")?,
                consensus: consensus
                    .map(|value| {
                        let settings: ConsensusSettings = serde_json::from_value(value.clone())
                            .map_err(|error| {
                                format!("Invalid Networking consensus settings: {error}")
                            })?;
                        Membership::new(&settings.cluster_id, &settings.voter_id, &settings.voters)
                            .map_err(|error| error.to_string())
                    })
                    .transpose()?,
            }),
            _ => Err("Invalid Networking mode.".into()),
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Self::Disabled => None,
            Self::Hub { name, .. } | Self::Peer { name, .. } => Some(name),
        }
    }
}

fn field<'a>(mesh: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>, String> {
    match mesh.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim()).filter(|value| !value.is_empty())),
        _ => Err(format!("Networking {name} must be text.")),
    }
}

fn credential(mesh: &Map<String, Value>, name: &str) -> Result<Option<String>, String> {
    field(mesh, name)?
        .map(|reference| {
            reference
                .strip_prefix("credential:")
                .filter(|target| !target.trim().is_empty() && !target.contains('\0'))
                .map(str::to_owned)
                .ok_or_else(|| format!("Re-enter the Networking {name} in Settings."))
        })
        .transpose()
}

fn read_credential(target: &str) -> Result<String, String> {
    let secret = WindowsCredentialStore
        .read(target)
        .map_err(|error| format!("Could not read the Networking credential: {error}"))?;
    if secret.trim().is_empty() {
        return Err("The Networking credential is empty.".into());
    }
    Ok(secret)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub connected: bool,
    pub status: String,
    pub local_node: Option<String>,
    pub peers: Vec<OnlinePeer>,
    pub raft: Option<RaftStatus>,
    #[serde(skip)]
    pub(crate) results: Option<ResultEndpoint>,
    #[serde(skip)]
    pub(crate) files: Option<FileTransport>,
    #[serde(skip)]
    pub(crate) hub_store: Option<crate::hub_files::Client>,
    #[serde(skip)]
    pub(crate) jobs: Option<Jobs>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RaftStatus {
    cluster_id: String,
    voter_id: String,
    role: &'static str,
    leader_id: Option<String>,
    ready: bool,
    online_voters: usize,
    total_voters: usize,
    term: u64,
    commit_index: u64,
    result: Option<CommittedResult>,
}

impl Snapshot {
    fn inactive(name: Option<&str>, status: impl Into<String>) -> Self {
        Self {
            connected: false,
            status: status.into(),
            local_node: name.map(str::to_owned),
            peers: Vec::new(),
            raft: None,
            results: None,
            files: None,
            hub_store: None,
            jobs: None,
        }
    }

    fn online(name: &str, peers: Vec<OnlinePeer>, files: FileTransport, jobs: Jobs) -> Self {
        Self {
            connected: true,
            status: "Connected".into(),
            local_node: Some(name.into()),
            peers,
            raft: None,
            results: None,
            files: Some(files),
            hub_store: None,
            jobs: Some(jobs),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OnlinePeer {
    pub display_name: String,
    pub node_id: Option<String>,
    pub services: Vec<String>,
    pub os: Option<String>,
    pub is_self: bool,
}

type Desired = Option<Result<Config, String>>;

struct ActiveVoter<'a> {
    membership: &'a Membership,
    voter: Voter,
    publisher: PublishSession,
}

pub struct Mesh {
    desired: watch::Sender<Desired>,
    view: watch::Receiver<Snapshot>,
    task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

#[derive(Clone)]
struct DesktopServices {
    inbox: Arc<PathBuf>,
    jobs: Jobs,
}

impl Mesh {
    pub fn start(
        config: Result<Config, String>,
        consensus_folder: PathBuf,
        inbox: PathBuf,
        jobs: Jobs,
    ) -> Self {
        let (desired, changes) = watch::channel(Some(config));
        let (publish, view) = watch::channel(Snapshot::inactive(None, "Starting"));
        let services = DesktopServices {
            inbox: Arc::new(inbox),
            jobs,
        };
        let task = tauri::async_runtime::spawn(run(changes, publish, consensus_folder, services));
        Self {
            desired,
            view,
            task: Mutex::new(Some(task)),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.view.clone()
    }

    pub fn apply(&self, config: Config) {
        self.desired.send_if_modified(|desired| {
            if desired
                .as_ref()
                .is_some_and(|current| current.as_ref() == Ok(&config))
            {
                return false;
            }
            *desired = Some(Ok(config));
            true
        });
    }

    pub async fn shutdown(&self) {
        self.desired.send_replace(None);
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

#[tauri::command]
pub fn mesh_status(mesh: State<'_, Mesh>) -> Snapshot {
    mesh.view.borrow().clone()
}

async fn run(
    mut desired: watch::Receiver<Desired>,
    view: watch::Sender<Snapshot>,
    consensus_folder: PathBuf,
    services: DesktopServices,
) {
    let node_id = Uuid::new_v4().simple().to_string();
    let mut last_publisher: Option<(Membership, String, PublishSession)> = None;
    loop {
        if desired.has_changed().is_err() {
            return;
        }
        let Some(config) = desired.borrow_and_update().clone() else {
            return;
        };
        let config = match config {
            Ok(Config::Disabled) => {
                view.send_replace(Snapshot::inactive(None, "Disabled"));
                if desired.changed().await.is_err() {
                    return;
                }
                continue;
            }
            Err(error) => {
                view.send_replace(Snapshot::inactive(None, error));
                if desired.changed().await.is_err() {
                    return;
                }
                continue;
            }
            Ok(config) => config,
        };
        view.send_replace(Snapshot::inactive(config.name(), "Connecting"));
        let result = match &config {
            Config::Hub { name, url, token } => {
                hub(
                    name,
                    &node_id,
                    url,
                    token.as_deref(),
                    &mut desired,
                    &view,
                    &services,
                )
                .await
            }
            Config::Peer {
                name,
                pair_key,
                consensus,
            } => {
                let voter = consensus
                    .as_ref()
                    .map(|membership| {
                        let election = 2000 + (Uuid::new_v4().as_u128() % 2001) as u64;
                        let voter =
                            Voter::open(membership.clone(), &consensus_folder, election, 500)
                                .map_err(|error| {
                                    format!("Could not open the Raft voter store: {error}")
                                })?;
                        let publisher = match &last_publisher {
                            Some((current, key, session))
                                if current == membership && key == pair_key =>
                            {
                                session.clone()
                            }
                            _ => {
                                let session = PublishSession::default();
                                last_publisher =
                                    Some((membership.clone(), pair_key.clone(), session.clone()));
                                session
                            }
                        };
                        Ok::<_, String>(ActiveVoter {
                            membership,
                            voter,
                            publisher,
                        })
                    })
                    .transpose();
                match voter {
                    Ok(voter) => {
                        peer(
                            name,
                            &node_id,
                            pair_key,
                            voter,
                            &mut desired,
                            &view,
                            &services,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                }
            }
            Config::Disabled => unreachable!(),
        };
        services.jobs.cancel_incoming();
        if let Err(error) = result {
            view.send_replace(Snapshot::inactive(
                config.name(),
                format!("{error} Retrying…"),
            ));
            tokio::select! {
                _ = sleep(RETRY) => {}
                result = desired.changed() => if result.is_err() { return; },
            }
        }
    }
}

async fn hub(
    name: &str,
    node_id: &str,
    url: &Url,
    token: Option<&str>,
    desired: &mut watch::Receiver<Desired>,
    view: &watch::Sender<Snapshot>,
    services: &DesktopServices,
) -> Result<(), String> {
    let token = token.map(read_credential).transpose()?;
    let registration = Register {
        node_name: name.into(),
        node_id: Some(node_id.into()),
        capabilities: Some(Capabilities {
            services: vec![
                MESH_PING.into(),
                FILE_TRANSFER.into(),
                FILE_SEGMENTS.into(),
                "mesh.binary-streams".into(),
                artifact::TOPIC.into(),
                mesh_jobs::SERVICE.into(),
            ],
            tools: None,
            skills: None,
            os_description: Some("Windows".into()),
        }),
    };
    let (mut connection, registered) = tokio::select! {
        biased;
        _ = desired.changed() => return Ok(()),
        connection = HubConnection::connect(url.as_str(), token.as_deref(), &registration) =>
            connection.map_err(|error| error.to_string())?,
    };
    let local = registered.node_name;
    let hub_store = crate::hub_files::Client::new(url, token.as_deref(), &local)?;
    let (lanes, mut readers) = if registered
        .features
        .as_ref()
        .is_some_and(|features| features.iter().any(|feature| feature == "stream-lanes"))
    {
        let attached = tokio::select! {
            _ = desired.changed() => return Ok(()),
            result = Lanes::attach(url.as_str(), token.as_deref(), &local, node_id) => result,
        };
        attached.map_or((None, None), |(lanes, readers)| {
            (Some(lanes), Some(readers))
        })
    } else {
        (None, None)
    };
    let (files, mut writes) = HubFiles::new(lanes);
    let mut receiving = JoinSet::new();
    let mut held: Option<(tokio::sync::mpsc::Sender<Envelope>, Envelope, Instant)> = None;
    view.send_replace(hub_view(
        &local,
        registered.presence,
        files.clone(),
        hub_store.clone(),
        services.jobs.clone(),
    ));
    loop {
        let message = tokio::select! {
            _ = desired.changed() => {
                receiving.shutdown().await;
                let _ = timeout(IO_TIMEOUT, connection.close()).await;
                return Ok(());
            }
            Some(write) = writes.recv() => {
                if write.written.as_ref().is_some_and(|ack| ack.is_closed()) {
                    continue;
                }
                send_hub(&mut connection, write.frame).await?;
                if let Some(ack) = write.written { let _ = ack.send(()); }
                continue;
            }
            _ = receiving.join_next(), if !receiving.is_empty() => continue,
            reserved = async {
                let (route, _, deadline) = held.as_ref().expect("held file frame");
                timeout_at(*deadline, route.clone().reserve_owned()).await
            }, if held.is_some() => {
                let (route, frame, _) = held.take().unwrap();
                if let Ok(Ok(permit)) = reserved {
                    permit.send(frame);
                } else if let Some(failure) = files.stalled(&route, &frame) {
                    send_hub(&mut connection, failure).await?;
                }
                continue;
            }
            lane = async { readers.as_mut().unwrap().read().await }, if held.is_none() && readers.is_some() => {
                Some(Frame::Envelope(lane.map_err(|error| error.to_string())?))
            }
            message = connection.receive(), if held.is_none() => message.map_err(|error| error.to_string())?,
        };
        let envelope = match message {
            Some(frame) => lanes::wire_message(frame).map_err(|error| error.to_string())?,
            None => return Err("The Hub disconnected.".into()),
        };
        let envelope = match files.deliver(envelope) {
            Delivery::Unmatched(envelope) => envelope,
            Delivery::Delivered => continue,
            Delivery::Blocked(route, frame) => {
                held = Some((route, frame, Instant::now() + Duration::from_secs(45)));
                continue;
            }
            Delivery::Failed(failure) => {
                send_hub(&mut connection, failure).await?;
                continue;
            }
        };
        if envelope.kind == PEERS_UPDATED {
            if let Ok(presence) = envelope.decode() {
                view.send_replace(hub_view(
                    &local,
                    presence,
                    files.clone(),
                    hub_store.clone(),
                    services.jobs.clone(),
                ));
            }
        } else if inbox_stream(&envelope) {
            match files.inbound(&envelope) {
                Ok(Opened::Started(mut stream)) => {
                    let inbox = Arc::clone(&services.inbox);
                    receiving.spawn(async move {
                        let _ = receive_inbox_stream(&mut stream, envelope, &inbox).await;
                    });
                }
                Ok(Opened::Joined(delivery)) => match delivery {
                    Delivery::Blocked(route, frame) => {
                        held = Some((route, frame, Instant::now() + Duration::from_secs(45)))
                    }
                    Delivery::Failed(frame) => send_hub(&mut connection, frame).await?,
                    _ => {}
                },
                Err(error) => {
                    if !envelope.payload["streamId"]
                        .as_str()
                        .is_some_and(|id| Uuid::parse_str(id).is_ok())
                    {
                        continue;
                    }
                    let reject = Envelope::new(
                        "stream_accept",
                        &json!({
                            "streamId": envelope.payload["streamId"], "accepted": false,
                            "metadata": {}, "error": error.to_string()
                        }),
                    )
                    .map_err(|error| error.to_string())?;
                    send_hub(&mut connection, reject).await?;
                }
            }
        } else if envelope.kind == RPC_REQUEST
            && let Ok(request) = envelope.decode::<RpcRequest>()
        {
            if receiving.len() >= 32 || request.topic == MESH_PING {
                let response = request
                    .ping_reply(&local)
                    .unwrap_or_else(|| unavailable(request.correlation_id));
                send_hub(
                    &mut connection,
                    Envelope::new(RPC_RESPONSE, &response).map_err(|error| error.to_string())?,
                )
                .await?;
                continue;
            }
            let jobs = services.jobs.clone();
            let hub = files.clone();
            let local = local.clone();
            receiving.spawn(async move {
                let response = reply(request, &local, &jobs, FileTransport::Hub(hub.clone())).await;
                if let Ok(frame) = Envelope::new(RPC_RESPONSE, &response) {
                    let _ = hub.write(frame).await;
                }
            });
        }
    }
}

async fn send_hub(connection: &mut HubConnection, envelope: Envelope) -> Result<(), String> {
    timeout(IO_TIMEOUT, connection.send(envelope))
        .await
        .map_err(|_| "The Hub send timed out.".to_string())?
        .map_err(|error| error.to_string())
}

fn hub_view(
    name: &str,
    presence: Presence,
    files: HubFiles,
    store: crate::hub_files::Client,
    jobs: Jobs,
) -> Snapshot {
    let mut infos = presence.peer_infos.unwrap_or_default();
    let peers = presence
        .peers
        .into_iter()
        .map(|display_name| {
            let info = infos
                .iter()
                .position(|peer| peer.display_name.eq_ignore_ascii_case(&display_name))
                .map(|index| infos.swap_remove(index));
            let (node_id, services, os) = info
                .map(|peer| {
                    (
                        Some(peer.node_id),
                        peer.capabilities.services,
                        peer.capabilities.os_description,
                    )
                })
                .unwrap_or_default();
            OnlinePeer {
                is_self: name.eq_ignore_ascii_case(&display_name),
                display_name,
                node_id,
                services,
                os,
            }
        })
        .collect();
    let mut snapshot = Snapshot::online(name, peers, FileTransport::Hub(files), jobs);
    snapshot.hub_store = Some(store);
    snapshot
}

async fn peer(
    name: &str,
    node_id: &str,
    pair_key: &str,
    consensus: Option<ActiveVoter<'_>>,
    desired: &mut watch::Receiver<Desired>,
    view: &watch::Sender<Snapshot>,
    services: &DesktopServices,
) -> Result<(), String> {
    let key = PairKey::new(&read_credential(pair_key)?).map_err(|error| error.to_string())?;
    let voter_id = consensus
        .as_ref()
        .map_or(node_id, |active| active.membership.voter());
    let peer = tokio::select! {
        biased;
        _ = desired.changed() => return Ok(()),
        peer = PeerNode::start_as(name, voter_id.into(), key, DISCOVERY_PORT, Ipv4Addr::UNSPECIFIED, vec![MESH_PING.into(), FILE_TRANSFER.into(), FILE_SEGMENTS.into(), artifact::TOPIC.into(), mesh_jobs::SERVICE.into()]) =>
            peer.map_err(|error| error.to_string())?,
    };
    let files = FileTransport::Peer(peer.dialer());
    if let Some(ActiveVoter {
        membership,
        voter,
        publisher,
    }) = consensus
    {
        let peers = peer.peers();
        let jobs = services.jobs.clone();
        let transport = files.clone();
        let local = name.to_owned();
        let node = Node::start_with_services(
            peer,
            voter,
            services.inbox.as_ref().clone(),
            move |request| {
                let (jobs, transport, local) = (jobs.clone(), transport.clone(), local.clone());
                Box::pin(async move { Some(reply(request, &local, &jobs, transport).await) })
            },
        )
        .map_err(|error| error.to_string())?;
        let results = ResultEndpoint::new(node.result_rpc(), publisher);
        let result = tokio::select! {
            biased;
            _ = desired.changed() => Ok(()),
            result = show_voter(peers, node.views(), membership, view, results,
                Snapshot::online(name, Vec::new(), files, services.jobs.clone())) => result,
        };
        return node
            .shutdown()
            .await
            .map_err(|error| error.to_string())
            .and(result);
    }
    let result = tokio::select! {
        biased;
        _ = desired.changed() => Ok(()),
        result = show_peers(&peer, view, Snapshot::online(name, Vec::new(), files.clone(), services.jobs.clone())) => result,
        result = peer_requests(&peer, name, services, &files) => result,
    };
    let stopped = peer.shutdown().await.map_err(|error| error.to_string());
    result.and(stopped)
}

async fn show_peers(
    peer: &PeerNode,
    view: &watch::Sender<Snapshot>,
    base: Snapshot,
) -> Result<(), String> {
    let mut peers = peer.peers();
    loop {
        let online = peer_list(&peers.borrow_and_update());
        view.send_replace(Snapshot {
            peers: online,
            ..base.clone()
        });
        peers
            .changed()
            .await
            .map_err(|_| "P2P discovery stopped.".to_string())?;
    }
}

fn peer_list(peers: &[DiscoveredPeer]) -> Vec<OnlinePeer> {
    peers
        .iter()
        .map(|peer| OnlinePeer {
            display_name: peer.name.clone(),
            node_id: Some(peer.instance_id.clone()),
            services: peer.services.clone(),
            os: None,
            is_self: false,
        })
        .collect()
}

async fn show_voter(
    mut peers: watch::Receiver<Vec<DiscoveredPeer>>,
    mut raft: watch::Receiver<View>,
    membership: &Membership,
    publish: &watch::Sender<Snapshot>,
    results: ResultEndpoint,
    base: Snapshot,
) -> Result<(), String> {
    let mut last_commit = None;
    let mut result = None;
    loop {
        let snapshot = {
            let peers = peers.borrow_and_update();
            let raft = raft.borrow_and_update();
            if last_commit != Some(raft.state.commit_index) {
                result = raft.committed_result().map_err(|error| error.to_string())?;
                last_commit = Some(raft.state.commit_index);
            }
            let mut snapshot = Snapshot {
                peers: peer_list(&peers),
                ..base.clone()
            };
            snapshot.results = Some(results.clone());
            snapshot.raft = Some(RaftStatus {
                cluster_id: membership.cluster().into(),
                voter_id: membership.voter().into(),
                role: match raft.role {
                    Role::Follower => "Follower",
                    Role::Candidate => "Candidate",
                    Role::Leader => "Leader",
                },
                leader_id: raft.leader.clone(),
                ready: raft.ready,
                online_voters: 1 + peers
                    .iter()
                    .filter(|peer| membership.voters().contains(&peer.instance_id))
                    .count(),
                total_voters: membership.voters().len(),
                term: raft.state.term,
                commit_index: raft.state.commit_index,
                result: result.clone(),
            });
            snapshot
        };
        publish.send_replace(snapshot);
        tokio::select! {
            changed = peers.changed() => changed.map_err(|_| "P2P discovery stopped.".to_string())?,
            changed = raft.changed() => changed.map_err(|_| "The Raft voter stopped.".to_string())?,
        }
    }
}

async fn peer_requests(
    peer: &PeerNode,
    name: &str,
    services: &DesktopServices,
    transport: &FileTransport,
) -> Result<(), String> {
    let mut requests = JoinSet::new();
    let transfers = P2pTransfers::default();
    loop {
        while requests.try_join_next().is_some() {}
        if requests.len() >= 16 {
            let _ = requests.join_next().await;
        }
        match peer.accept().await {
            Ok(channel) => {
                let name = name.to_owned();
                let services = services.clone();
                let transport = transport.clone();
                let transfers = transfers.clone();
                requests.spawn(async move {
                    let _ = respond_on_peer(channel, &name, services, transport, transfers).await;
                });
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

async fn respond_on_peer(
    mut channel: PeerChannel,
    name: &str,
    services: DesktopServices,
    transport: FileTransport,
    transfers: P2pTransfers,
) -> std::io::Result<()> {
    if let Some(request) = timeout(IO_TIMEOUT, channel.receive()).await?? {
        if inbox_stream(&request) {
            transfers.receive(channel, request, &services.inbox).await?;
        } else if request.kind == RPC_REQUEST
            && let Ok(request) = request.decode::<RpcRequest>()
        {
            let response = reply(request, name, &services.jobs, transport).await;
            timeout(
                IO_TIMEOUT,
                channel.send(Envelope::new(RPC_RESPONSE, &response)?),
            )
            .await??;
        }
    }
    Ok(())
}

async fn reply(
    request: RpcRequest,
    name: &str,
    jobs: &Jobs,
    transport: FileTransport,
) -> RpcResponse {
    if let Some(response) = request.ping_reply(name) {
        return response;
    }
    let id = request.correlation_id.clone();
    jobs.handle(request, transport, name)
        .await
        .unwrap_or_else(|| unavailable(id))
}

fn unavailable(correlation_id: String) -> RpcResponse {
    RpcResponse {
        correlation_id,
        success: false,
        payload: Value::Null,
        error: Some("Mesh RPC is unavailable.".into()),
        is_transient: false,
    }
}
