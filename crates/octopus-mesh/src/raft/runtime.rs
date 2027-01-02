use super::results::{LatestResult, MAX_ENTRY, Publish, PublishStatus, SNAPSHOT_INTERVAL};
use super::*;
use crate::{
    file_transfer::{P2pTransfers, inbox_stream},
    peer::PeerNode,
    protocol::{RPC_REQUEST, RPC_RESPONSE, RpcRequest, RpcResponse},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct View {
    pub role: Role,
    pub leader: Option<String>,
    pub ready: bool,
    pub state: State,
    pub snapshot: Option<Snapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CommittedResult {
    pub index: u64,
    pub value: serde_json::Value,
}

impl View {
    pub fn committed_result(&self) -> io::Result<Option<CommittedResult>> {
        Ok(LatestResult::recover(&self.state, self.snapshot.as_ref())?
            .committed()?
            .map(|(index, value)| CommittedResult { index, value }))
    }
}

pub struct Node {
    client: Client,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

#[derive(Clone)]
pub struct ResultRpc(mpsc::Sender<Command>);

impl ResultRpc {
    pub async fn invoke(&self, topic: &str, payload: serde_json::Value) -> io::Result<RpcResponse> {
        let (reply, received) = oneshot::channel();
        self.0
            .send(Command::ResultRpc {
                topic: topic.into(),
                payload,
                reply,
            })
            .await
            .map_err(|_| closed())?;
        received.await.map_err(|_| closed())
    }
}

#[derive(Clone)]
struct Client {
    commands: mpsc::Sender<Command>,
    views: watch::Receiver<View>,
}

enum Command {
    Propose(String, String, oneshot::Sender<io::Result<Entry>>),
    Read(oneshot::Sender<io::Result<u64>>),
    Compact(u64, serde_json::Value, oneshot::Sender<io::Result<()>>),
    ResultRpc {
        topic: String,
        payload: serde_json::Value,
        reply: oneshot::Sender<RpcResponse>,
    },
}

enum Event {
    Connected(Option<String>, Option<Box<Link>>),
    Message(Message),
    Snapshot(String, SnapshotChunk),
    Ack(String, SnapshotAck),
    Closed(String, Uuid),
}

struct LiveLink {
    session: Uuid,
    outbound: bool,
    outgoing: mpsc::Sender<Packet>,
}

enum Packet {
    Message(Message),
    Snapshot(u64, Snapshot),
    Ack(SnapshotAck),
}

struct Download {
    term: u64,
    index: u64,
    last_term: u64,
    data: Vec<u8>,
}

#[derive(Default)]
struct Runtime {
    links: BTreeMap<String, LiveLink>,
    dialing: BTreeSet<String>,
    dial_attempts: BTreeMap<String, Instant>,
    writes: BTreeMap<u64, (u64, oneshot::Sender<io::Result<Entry>>)>,
    reads: BTreeMap<String, oneshot::Sender<io::Result<u64>>>,
    downloads: BTreeMap<String, Download>,
    snapshot_attempts: BTreeMap<String, Instant>,
}

impl Node {
    pub fn start(peer: PeerNode, voter: Voter) -> io::Result<Self> {
        Self::start_inner(peer, voter, None)
    }

    pub fn start_with_files(peer: PeerNode, voter: Voter, inbox: PathBuf) -> io::Result<Self> {
        Self::start_inner(peer, voter, Some(DesktopDispatch { inbox, rpc: None }))
    }

    pub fn start_with_services(
        peer: PeerNode,
        voter: Voter,
        inbox: PathBuf,
        rpc: impl Fn(RpcRequest) -> RpcFuture + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::start_inner(
            peer,
            voter,
            Some(DesktopDispatch {
                inbox,
                rpc: Some(Box::new(rpc)),
            }),
        )
    }

    fn start_inner(
        peer: PeerNode,
        voter: Voter,
        desktop: Option<DesktopDispatch>,
    ) -> io::Result<Self> {
        if peer.instance_id() != voter.membership.voter() {
            return Err(invalid(
                "P2P instance ID must equal the fixed Raft voter ID.",
            ));
        }
        let (commands, incoming) = mpsc::channel(32);
        let (published, views) = watch::channel(view(&voter));
        let (stop, shutdown) = oneshot::channel();
        let client = Client { commands, views };
        let task = tokio::spawn(run(
            Arc::new(peer),
            voter,
            incoming,
            published,
            client.clone(),
            shutdown,
            desktop.map(Arc::new),
        ));
        Ok(Self { client, stop, task })
    }

    pub fn views(&self) -> watch::Receiver<View> {
        self.client.views.clone()
    }

    pub fn result_rpc(&self) -> ResultRpc {
        ResultRpc(self.client.commands.clone())
    }

    pub async fn propose(&self, kind: String, payload: String) -> io::Result<Entry> {
        self.client.propose(kind, payload).await
    }

    pub async fn read_index(&self) -> io::Result<u64> {
        self.client.read_index().await
    }

    pub async fn shutdown(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.task.await.map_err(io::Error::other)?
    }

    pub async fn compact(&self, index: u64, result: serde_json::Value) -> io::Result<()> {
        let (reply, received) = oneshot::channel();
        self.client
            .commands
            .send(Command::Compact(index, result, reply))
            .await
            .map_err(|_| closed())?;
        received.await.map_err(|_| closed())?
    }
}

pub type RpcFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<RpcResponse>> + Send>>;
type RpcHandler = Box<dyn Fn(RpcRequest) -> RpcFuture + Send + Sync>;

struct DesktopDispatch {
    inbox: PathBuf,
    rpc: Option<RpcHandler>,
}

impl Client {
    async fn propose(&self, kind: String, payload: String) -> io::Result<Entry> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::Propose(kind, payload, reply))
            .await
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }

    async fn read_index(&self) -> io::Result<u64> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::Read(reply))
            .await
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }

    async fn result_at(&self, index: u64) -> io::Result<LatestResult> {
        let mut views = self.views.clone();
        let view = views
            .wait_for(|view| view.state.commit_index >= index)
            .await
            .map_err(|_| closed())?;
        LatestResult::recover(&view.state, view.snapshot.as_ref())
    }

    async fn result_rpc(&self, peer: &PeerNode, mut request: RpcRequest) -> RpcResponse {
        let id = request.correlation_id.clone();
        let body = tokio::time::timeout(Duration::from_secs(5), async {
            if !(0..=5).contains(&request.hop_count) {
                return Err("Mesh hop limit (5) exceeded.");
            }
            if !matches!(
                request.topic.as_str(),
                "result.register_client" | "result.publish_latest" | "result.get_latest"
            ) {
                return Err("Unknown result RPC topic.");
            }
            let (role, leader) = {
                let view = self.views.borrow();
                (view.role, view.leader.clone())
            };
            if role != Role::Leader {
                request.target_node = leader.ok_or("NO_LEADER")?;
                if request.hop_count == 5 {
                    return Err("Mesh hop limit (5) exceeded.");
                }
                request.hop_count += 1;
                return peer
                    .invoke_rpc_request(request, |_, _| {})
                    .await
                    .map(|mut response| {
                        response.correlation_id.clone_from(&id);
                        response
                    })
                    .map_err(|_| "NO_LEADER");
            }
            let read = self.read_index().await.map_err(|_| "NO_LEADER")?;
            let state = self.result_at(read).await.map_err(|_| "RESULT_UNKNOWN")?;
            let payload = match request.topic.as_str() {
                "result.register_client" => {
                    let startup = request.payload["startupId"]
                        .as_str()
                        .filter(|id| !id.trim().is_empty() && id.len() <= MAX_ENTRY)
                        .ok_or("Invalid client registration request.")?;
                    if let Some(id) = state.client_id(startup) {
                        json!({"clientId":id})
                    } else {
                        let entry = self
                            .propose("register".into(), startup.into())
                            .await
                            .map_err(|_| "RESULT_UNKNOWN")?;
                        let id = self
                            .result_at(entry.index)
                            .await
                            .map_err(|_| "RESULT_UNKNOWN")?
                            .client_id(startup)
                            .ok_or("RESULT_UNKNOWN")?;
                        json!({"clientId":id})
                    }
                }
                "result.publish_latest" => {
                    let publish: Publish = serde_json::from_value(request.payload)
                        .map_err(|_| "Invalid publish request.")?;
                    if publish.client_id == 0 || publish.sequence == 0 {
                        return Err("Invalid publish request.");
                    }
                    let index = match state.publish_status(&publish) {
                        PublishStatus::Accepted(index) => index,
                        PublishStatus::Rejected(error) => return Err(error),
                        PublishStatus::Next => {
                            let encoded = serde_json::to_string(&publish)
                                .map_err(|_| "Invalid publish request.")?;
                            if encoded.len() > MAX_ENTRY {
                                return Err("Result exceeds the 64 KB Raft entry limit.");
                            }
                            let entry = self
                                .propose("publish".into(), encoded)
                                .await
                                .map_err(|_| "RESULT_UNKNOWN")?;
                            match self
                                .result_at(entry.index)
                                .await
                                .map_err(|_| "RESULT_UNKNOWN")?
                                .publish_status(&publish)
                            {
                                PublishStatus::Accepted(index) => index,
                                PublishStatus::Rejected(error) => return Err(error),
                                PublishStatus::Next => return Err("RESULT_UNKNOWN"),
                            }
                        }
                    };
                    json!({"success":true,"index":index,"error":null})
                }
                _ => state.latest().map_err(|_| "RESULT_UNKNOWN")?,
            };
            Ok(RpcResponse {
                correlation_id: id.clone(),
                success: true,
                payload,
                error: None,
                is_transient: false,
            })
        })
        .await;
        let error = match body {
            Ok(Ok(response)) => return response,
            Ok(Err(error)) => error,
            Err(_) => "RESULT_UNKNOWN",
        };
        RpcResponse {
            correlation_id: id,
            success: false,
            payload: json!({}),
            error: Some(error.into()),
            is_transient: false,
        }
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Raft node stopped.")
}

fn view(voter: &Voter) -> View {
    View {
        role: voter.role(),
        leader: voter.leader().map(str::to_owned),
        ready: voter.ready(),
        state: voter.state().clone(),
        snapshot: voter.snapshot().cloned(),
    }
}

async fn run(
    peer: Arc<PeerNode>,
    mut voter: Voter,
    mut commands: mpsc::Receiver<Command>,
    views: watch::Sender<View>,
    client: Client,
    mut shutdown: oneshot::Receiver<()>,
    desktop: Option<Arc<DesktopDispatch>>,
) -> io::Result<()> {
    let files = P2pTransfers::default();
    let mut runtime = Runtime::default();
    let mut workers = JoinSet::new();
    let (events, mut incoming) = mpsc::channel(128);
    let mut interval = tokio::time::interval(Duration::from_millis(50));
    let started = Instant::now();
    let membership = voter.membership.clone();
    let discovered = peer.peers();
    loop {
        let now = started.elapsed().as_millis() as u64;
        let effects = tokio::select! {
            _ = &mut shutdown => break,
            _ = interval.tick() => {
                for remote in discovered.borrow().iter() {
                    let id = &remote.instance_id;
                    if !membership.voters.contains(id) || runtime.links.contains_key(id)
                        || runtime.dial_attempts.get(id).is_some_and(|last| last.elapsed() < Duration::from_millis(500))
                        || !runtime.dialing.insert(id.clone()) { continue; }
                    runtime.dial_attempts.insert(id.clone(), Instant::now());
                    let peer = Arc::clone(&peer);
                    let id = id.clone();
                    let members = membership.clone();
                    let events = events.clone();
                    workers.spawn(async move {
                        let link = tokio::time::timeout(Duration::from_secs(2), async {
                            Link::connect(peer.connect(&id).await?, members, &id).await
                        }).await.ok().and_then(Result::ok);
                        let _ = events.send(Event::Connected(Some(id), link.map(Box::new))).await;
                    });
                }
                voter.tick(now)?
            }
            socket = peer.accept_socket(), if workers.len() < membership.voters.len() * 3 + 16 => {
                let socket = socket?;
                let peer = Arc::clone(&peer);
                let members = membership.clone();
                let events = events.clone();
                let client = client.clone();
                let desktop = desktop.clone();
                let files = files.clone();
                workers.spawn(async move {
                    let handshake = tokio::time::timeout(Duration::from_secs(3), async {
                        let mut channel = peer.authenticate(socket).await?;
                        let first = channel.receive().await?.ok_or_else(closed)?;
                        Ok::<_, io::Error>((channel, first))
                    }).await;
                    let Ok(Ok((mut channel, first))) = handshake else { return };
                    if inbox_stream(&first)
                        && let Some(desktop) = &desktop
                    {
                        let _ = files.receive(channel, first, &desktop.inbox).await;
                        return;
                    }
                    if first.kind == RPC_REQUEST {
                        if let Ok(request) = first.decode::<RpcRequest>() {
                            let id = request.correlation_id.clone();
                            let response = if let Some(response) = request.ping_reply(peer.name()) {
                                Some(response)
                            } else if request.topic.starts_with("result.") {
                                Some(client.result_rpc(&peer, request).await)
                            } else if let Some(rpc) = desktop.as_ref().and_then(|desktop| desktop.rpc.as_ref()) {
                                rpc(request).await
                            } else {
                                None
                            }.unwrap_or_else(|| RpcResponse { correlation_id: id, success: false,
                                payload: serde_json::Value::Null, error: Some("Mesh RPC is unavailable.".into()), is_transient: false });
                            if let Ok(envelope) = Envelope::new(RPC_RESPONSE, &response) {
                                let _ = channel.send(envelope).await;
                            }
                        }
                        return;
                    }
                    let link = Link::accept(channel, first, members).await.ok();
                    let _ = events.send(Event::Connected(None, link.map(Box::new))).await;
                });
                continue;
            }
            _ = workers.join_next(), if !workers.is_empty() => continue,
            event = incoming.recv() => match event {
                Some(Event::Connected(direction, link)) => {
                    let outbound = direction.is_some();
                    if let Some(id) = direction { runtime.dialing.remove(&id); }
                    if let Some(link) = link {
                        runtime.attach(*link, outbound, &events, &mut workers);
                    }
                    continue;
                }
                Some(Event::Closed(remote, id)) => {
                    if runtime.links.get(&remote).is_some_and(|link| link.session == id) {
                        runtime.links.remove(&remote);
                        runtime.downloads.remove(&remote);
                        runtime.snapshot_attempts.remove(&remote);
                    }
                    continue;
                }
                Some(Event::Message(message)) => voter.step(message, now)?,
                Some(Event::Snapshot(remote, chunk)) => {
                    runtime.snapshot_chunk(&mut voter, remote, chunk, now)?;
                    Effects::default()
                }
                Some(Event::Ack(remote, ack)) => voter.snapshot_ack(&remote, ack, now)?,
                None => break,
            },
            command = commands.recv() => match command {
                Some(Command::Propose(kind, payload, reply)) => {
                    match voter.propose(kind, payload) {
                        Ok(effects) => {
                            runtime.writes.insert(voter.last(), (voter.state.term, reply));
                            effects
                        }
                        Err(error) if voter.failed => return Err(error),
                        Err(error) => { let _ = reply.send(Err(error)); continue; }
                    }
                }
                Some(Command::Read(reply)) => {
                    let context = Uuid::new_v4().simple().to_string();
                    match voter.begin_read(context.clone()) {
                        Ok(effects) => { runtime.reads.insert(context, reply); effects }
                        Err(error) if voter.failed => return Err(error),
                        Err(error) => { let _ = reply.send(Err(error)); continue; }
                    }
                }
                Some(Command::Compact(index, value, reply)) => {
                    let result = voter.compact(index, value);
                    let _ = reply.send(result);
                    voter.check()?;
                    Effects::default()
                }
                Some(Command::ResultRpc { topic, payload, mut reply }) => {
                    let peer = Arc::clone(&peer);
                    let client = client.clone();
                    let request = RpcRequest {
                        correlation_id: Uuid::new_v4().simple().to_string(),
                        caller_node: peer.name().into(),
                        target_node: peer.name().into(),
                        topic,
                        payload,
                        trace_id: Uuid::new_v4().simple().to_string(),
                        hop_count: 0,
                    };
                    workers.spawn(async move {
                        tokio::select! {
                            biased;
                            _ = reply.closed() => {}
                            response = client.result_rpc(&peer, request) => { let _ = reply.send(response); }
                        }
                    });
                    continue;
                }
                None => break,
            }
        };
        runtime.apply(effects, &voter);
        let state = voter.state();
        if state.commit_index - state.snapshot_index >= SNAPSHOT_INTERVAL
            && let Ok(result) = LatestResult::recover(state, voter.snapshot())
        {
            voter.compact(state.commit_index, result.snapshot()?)?;
        }
        let latest = view(&voter);
        views.send_if_modified(|old| {
            if old.role == latest.role
                && old.leader == latest.leader
                && old.ready == latest.ready
                && old.state == latest.state
                && old.snapshot == latest.snapshot
            {
                return false;
            }
            *old = latest;
            true
        });
    }
    workers.shutdown().await;
    if let Ok(peer) = Arc::try_unwrap(peer) {
        peer.shutdown().await?;
    }
    Ok(())
}

impl Runtime {
    fn attach(
        &mut self,
        link: Link,
        outbound: bool,
        events: &mpsc::Sender<Event>,
        workers: &mut JoinSet<()>,
    ) {
        let remote = link.remote.clone();
        let preferred = link.membership.voter < remote;
        if self
            .links
            .get(&remote)
            .is_some_and(|old| old.outbound == preferred || outbound != preferred)
        {
            return;
        }
        let session = Uuid::new_v4();
        let (outgoing, pending) = mpsc::channel(64);
        self.links.insert(
            remote.clone(),
            LiveLink {
                session,
                outbound,
                outgoing,
            },
        );
        let events = events.clone();
        workers.spawn(async move {
            let _ = exchange(link, pending, &events).await;
            let _ = events.send(Event::Closed(remote, session)).await;
        });
    }

    fn apply(&mut self, effects: Effects, voter: &Voter) {
        for message in effects.messages {
            let target = message.to.clone();
            self.send(&target, Packet::Message(message));
        }
        if let Some(snapshot) = voter.snapshot() {
            for remote in effects.snapshots_to_send {
                if !self.links.contains_key(&remote)
                    || self
                        .snapshot_attempts
                        .get(&remote)
                        .is_some_and(|last| last.elapsed() < Duration::from_secs(2))
                {
                    continue;
                }
                self.snapshot_attempts
                    .insert(remote.clone(), Instant::now());
                self.send(
                    &remote,
                    Packet::Snapshot(voter.state.term, snapshot.clone()),
                );
            }
        }
        for entry in effects.committed {
            if let Some((term, reply)) = self.writes.remove(&entry.index) {
                let result = if entry.term == term {
                    Ok(entry)
                } else {
                    Err(invalid("Raft leadership changed."))
                };
                let _ = reply.send(result);
            }
        }
        for context in effects.ready_reads {
            if let Some(reply) = self.reads.remove(&context) {
                let _ = reply.send(Ok(voter.state.commit_index));
            }
        }
        if voter.role != Role::Leader {
            for (_, (_, reply)) in std::mem::take(&mut self.writes) {
                let _ = reply.send(Err(invalid("Raft leadership changed.")));
            }
            for (_, reply) in std::mem::take(&mut self.reads) {
                let _ = reply.send(Err(invalid("Raft leadership changed.")));
            }
        }
        self.reads.retain(|_, reply| !reply.is_closed());
    }

    fn send(&mut self, target: &str, packet: Packet) {
        if let Some(link) = self.links.get(target)
            && link.outgoing.try_send(packet).is_err()
        {
            self.links.remove(target);
        }
    }

    fn snapshot_chunk(
        &mut self,
        voter: &mut Voter,
        remote: String,
        chunk: SnapshotChunk,
        now: u64,
    ) -> io::Result<()> {
        if chunk.leader_term < voter.state.term || chunk.index == 0 {
            return Ok(());
        }
        if chunk.offset == 0 {
            self.downloads.insert(
                remote.clone(),
                Download {
                    term: chunk.leader_term,
                    index: chunk.index,
                    last_term: chunk.last_included_term,
                    data: Vec::new(),
                },
            );
        }
        let Some(download) = self.downloads.get_mut(&remote) else {
            return Ok(());
        };
        if download.term != chunk.leader_term
            || download.index != chunk.index
            || download.last_term != chunk.last_included_term
            || download.data.len() != chunk.offset
            || chunk.data_base64.len() > (64_usize * 1024).div_ceil(3) * 4
        {
            self.downloads.remove(&remote);
            return Ok(());
        }
        let Ok(bytes) = STANDARD.decode(chunk.data_base64) else {
            self.downloads.remove(&remote);
            return Ok(());
        };
        if bytes.len() > 64 * 1024 || download.data.len() + bytes.len() > WAL_LIMIT + 36 {
            self.downloads.remove(&remote);
            return Ok(());
        }
        download.data.extend(bytes);
        if chunk.done {
            let data = self
                .downloads
                .remove(&remote)
                .expect("existing download")
                .data;
            if let Ok(snapshot) = Snapshot::decode(&data)
                && snapshot.last_included_index == chunk.index
                && snapshot.last_included_term == chunk.last_included_term
                && voter.install_snapshot(&remote, chunk.leader_term, snapshot, now)?
            {
                self.send(
                    &remote,
                    Packet::Ack(SnapshotAck {
                        leader_term: chunk.leader_term,
                        index: chunk.index,
                    }),
                );
            }
        }
        Ok(())
    }
}

async fn exchange(
    link: Link,
    mut pending: mpsc::Receiver<Packet>,
    events: &mpsc::Sender<Event>,
) -> io::Result<()> {
    let Link {
        channel,
        membership,
        remote,
    } = link;
    let (mut reader, mut writer) = channel.split();
    let receive = async {
        while let Some(frame) = reader.receive().await? {
            let event = match frame.kind.as_str() {
                "raft_message" => Event::Message(Link::decode_frame(frame, &membership, &remote)?),
                "raft_snapshot_chunk" => {
                    Event::Snapshot(remote.clone(), decode_snapshot_wire(frame, &membership)?)
                }
                "raft_snapshot_ack" => {
                    Event::Ack(remote.clone(), decode_snapshot_wire(frame, &membership)?)
                }
                _ => return Err(invalid("Unsupported Raft frame.")),
            };
            events.send(event).await.map_err(|_| closed())?;
        }
        Ok(())
    };
    let send = async {
        while let Some(packet) = pending.recv().await {
            match packet {
                Packet::Message(data) => {
                    writer
                        .send(Link::encode_frame(data, &membership, &remote)?)
                        .await?
                }
                Packet::Ack(ack) => {
                    writer
                        .send(snapshot_wire("raft_snapshot_ack", &membership, ack)?)
                        .await?
                }
                Packet::Snapshot(leader_term, snapshot) => {
                    let bytes = snapshot.encode()?;
                    let size = 64 * 1024;
                    for (index, chunk) in bytes.chunks(size).enumerate() {
                        writer
                            .send(snapshot_wire(
                                "raft_snapshot_chunk",
                                &membership,
                                SnapshotChunk {
                                    leader_term,
                                    index: snapshot.last_included_index,
                                    last_included_term: snapshot.last_included_term,
                                    offset: index * size,
                                    data_base64: STANDARD.encode(chunk),
                                    done: index * size + chunk.len() == bytes.len(),
                                },
                            )?)
                            .await?;
                    }
                }
            }
        }
        Ok(())
    };
    tokio::select! { result = receive => result, result = send => result }
}

fn snapshot_wire<T: Serialize>(kind: &str, members: &Membership, data: T) -> io::Result<Envelope> {
    Ok(Envelope::new(
        kind,
        &Wire {
            cluster_id: members.cluster.clone(),
            voters_hash: members.hash.clone(),
            data,
        },
    )?)
}

fn decode_snapshot_wire<T: serde::de::DeserializeOwned>(
    frame: Envelope,
    members: &Membership,
) -> io::Result<T> {
    let wire: Wire<T> = frame.decode()?;
    if wire.cluster_id != members.cluster || wire.voters_hash != members.hash {
        return Err(invalid("Invalid snapshot cluster."));
    }
    Ok(wire.data)
}
