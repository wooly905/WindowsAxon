use crate::protocol::{
    Envelope, RPC_REQUEST, RPC_RESPONSE, RemoteApprovalAnswer, RpcRequest, RpcResponse,
    TASK_APPROVAL_REQUEST, TASK_APPROVAL_RESPONSE, TASK_COMPLETE, TASK_DISPATCH,
    TaskApprovalRequest, TaskApprovalResponse, TaskComplete, TaskDispatch,
};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag, aead::AeadInPlace};
use base64::{Engine, engine::general_purpose::STANDARD};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream, UdpSocket,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAGIC: &[u8; 5] = b"WXNP\x01";
const LIMIT: usize = 4 * 1024 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(45);
const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 41, 52);
pub const DISCOVERY_PORT: u16 = 41520;

type Mac256 = Hmac<Sha256>;

pub struct PairKey {
    group: String,
    discovery: Zeroizing<[u8; 32]>,
    session: Zeroizing<[u8; 32]>,
}

impl PairKey {
    pub fn new(secret: &str) -> io::Result<Self> {
        let secret = secret.trim();
        if secret.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A P2P pair key is required.",
            ));
        }
        let mut master = Zeroizing::new([0; 32]);
        pbkdf2::pbkdf2_hmac::<Sha256>(
            secret.as_bytes(),
            b"WindowsAxon.Mesh.P2P.v1",
            100_000,
            &mut *master,
        );
        let group = expand::<16>(&master, b"group-id-v1");
        Ok(Self {
            group: group.iter().map(|byte| format!("{byte:02x}")).collect(),
            discovery: expand(&master, b"discovery-auth-v1"),
            session: expand(&master, b"session-key-v1"),
        })
    }
}

fn expand<const N: usize>(key: &[u8; 32], info: &[u8]) -> Zeroizing<[u8; N]> {
    let mut output = Zeroizing::new([0; N]);
    Hkdf::<Sha256>::from_prk(key)
        .expect("32-byte SHA-256 PRK")
        .expand(info, &mut *output)
        .expect("fixed output length");
    output
}

fn hmac(key: &[u8; 32], parts: &[&[u8]]) -> Mac256 {
    let mut mac = <Mac256 as Mac>::new_from_slice(key).expect("32-byte HMAC key");
    for part in parts {
        mac.update(part);
    }
    mac
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid authenticated Mesh message.",
    )
}

fn auth_failed() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Peer failed pair-key authentication.",
    )
}

fn random_nonce() -> io::Result<[u8; 32]> {
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    Ok(nonce)
}

pub struct PeerChannel {
    writer: PeerWriter,
    reader: PeerReader,
}

pub(crate) struct PeerWriter {
    tcp: OwnedWriteHalf,
    cipher: Aes256Gcm,
    sequence: u64,
    usable: bool,
}

pub(crate) struct PeerReader {
    tcp: OwnedReadHalf,
    cipher: Aes256Gcm,
    sequence: u64,
    usable: bool,
}

impl PeerChannel {
    pub async fn connect(address: SocketAddr, key: &PairKey) -> io::Result<Self> {
        tokio::time::timeout(HANDSHAKE, async {
            let mut tcp = TcpStream::connect(address).await?;
            let client = random_nonce()?;
            let tag = hmac(&key.session, &[b"c2s-hello", &client])
                .finalize()
                .into_bytes();
            tcp.write_all(&[MAGIC.as_slice(), &client, &tag].concat())
                .await?;
            let mut reply = [0; 64];
            tcp.read_exact(&mut reply).await?;
            let (server, tag) = reply.split_at(32);
            hmac(&key.session, &[b"s2c-hello", &client, server])
                .verify_slice(tag)
                .map_err(|_| auth_failed())?;
            Ok(Self::new(tcp, key, &client, server, true))
        })
        .await?
    }

    pub async fn accept(mut tcp: TcpStream, key: &PairKey) -> io::Result<Self> {
        tokio::time::timeout(HANDSHAKE, async {
            let mut hello = [0; 69];
            tcp.read_exact(&mut hello).await?;
            if &hello[..5] != MAGIC {
                return Err(invalid());
            }
            let client = &hello[5..37];
            hmac(&key.session, &[b"c2s-hello", client])
                .verify_slice(&hello[37..])
                .map_err(|_| auth_failed())?;
            let server = random_nonce()?;
            let tag = hmac(&key.session, &[b"s2c-hello", client, &server])
                .finalize()
                .into_bytes();
            tcp.write_all(&[server.as_slice(), &tag].concat()).await?;
            Ok(Self::new(tcp, key, client, &server, false))
        })
        .await?
    }

    fn new(tcp: TcpStream, key: &PairKey, client: &[u8], server: &[u8], initiator: bool) -> Self {
        let cipher = |label: &[u8]| {
            let derived = expand::<32>(&key.session, &[label, client, server].concat());
            Aes256Gcm::new_from_slice(derived.as_ref()).expect("32-byte AES key")
        };
        let c2s = cipher(b"c2s-aes-gcm");
        let s2c = cipher(b"s2c-aes-gcm");
        let (send_cipher, receive_cipher) = if initiator { (c2s, s2c) } else { (s2c, c2s) };
        let (reader, writer) = tcp.into_split();
        Self {
            reader: PeerReader {
                tcp: reader,
                cipher: receive_cipher,
                sequence: 0,
                usable: true,
            },
            writer: PeerWriter {
                tcp: writer,
                cipher: send_cipher,
                sequence: 0,
                usable: true,
            },
        }
    }

    pub async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
        self.writer.send(envelope).await
    }

    pub async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        self.reader.receive().await
    }

    pub(crate) fn split(self) -> (PeerReader, PeerWriter) {
        (self.reader, self.writer)
    }
}

impl PeerWriter {
    pub(crate) async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
        let mut data = serde_json::to_vec(&envelope)?;
        if !self.usable || data.is_empty() || data.len() > LIMIT {
            return Err(invalid());
        }
        let sequence = advance(&mut self.sequence)?;
        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce(sequence), &sequence, &mut data)
            .map_err(|_| invalid())?;
        let mut frame = Vec::with_capacity(20 + data.len());
        frame.extend((data.len() as u32).to_be_bytes());
        frame.extend(tag);
        frame.extend(data);
        self.usable = false;
        tokio::time::timeout(IO_TIMEOUT, self.tcp.write_all(&frame)).await??;
        self.usable = true;
        Ok(())
    }
}

impl PeerReader {
    pub(crate) async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        if !self.usable {
            return Err(invalid());
        }
        self.usable = false;
        let frame = tokio::time::timeout(IO_TIMEOUT, async {
            let mut length = [0; 4];
            if self.tcp.read(&mut length[..1]).await? == 0 {
                return Ok::<_, io::Error>(None);
            }
            self.tcp.read_exact(&mut length[1..]).await?;
            let length = u32::from_be_bytes(length) as usize;
            if !(1..=LIMIT).contains(&length) {
                return Err(invalid());
            }
            let mut tag = [0; 16];
            let mut data = vec![0; length];
            self.tcp.read_exact(&mut tag).await?;
            self.tcp.read_exact(&mut data).await?;
            Ok(Some((tag, data)))
        })
        .await??;
        let Some((tag, mut data)) = frame else {
            return Ok(None);
        };
        let sequence = advance(&mut self.sequence)?;
        self.cipher
            .decrypt_in_place_detached(
                &nonce(sequence),
                &sequence,
                &mut data,
                Tag::from_slice(&tag),
            )
            .map_err(|_| auth_failed())?;
        let envelope = serde_json::from_slice(&data)?;
        self.usable = true;
        Ok(Some(envelope))
    }
}

fn advance(sequence: &mut u64) -> io::Result<[u8; 8]> {
    let current = sequence.to_be_bytes();
    *sequence = sequence.checked_add(1).ok_or_else(invalid)?;
    Ok(current)
}

fn nonce(sequence: [u8; 8]) -> Nonce<aes_gcm::aead::consts::U12> {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&sequence);
    bytes.into()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Beacon {
    version: u8,
    group_id: String,
    instance_id: String,
    node_name: String,
    tcp_port: u16,
    #[serde(default)]
    leaving: bool,
    mac: String,
    services: Option<Vec<String>>,
    os_description: Option<String>,
}

impl Beacon {
    fn canonical(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.version,
            self.group_id,
            self.instance_id,
            self.node_name.trim(),
            self.tcp_port,
            u8::from(self.leaving)
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredPeer {
    pub instance_id: String,
    pub name: String,
    pub address: SocketAddr,
    pub leaving: bool,
    pub services: Vec<String>,
}

pub struct PeerNode {
    listener: Arc<PeerListener>,
    peers: watch::Receiver<Vec<DiscoveredPeer>>,
    stop: Option<oneshot::Sender<()>>,
    discovery: Option<JoinHandle<io::Result<()>>>,
}

#[derive(Clone)]
pub struct PeerDialer {
    listener: Weak<PeerListener>,
    peers: watch::Receiver<Vec<DiscoveredPeer>>,
}

impl PeerDialer {
    pub async fn connect(&self, name: &str) -> io::Result<PeerChannel> {
        let listener = self
            .listener
            .upgrade()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "P2P node stopped."))?;
        let peer = resolve_peer(&self.peers.borrow(), name)?;
        listener.connect(&peer).await
    }
}

impl PeerNode {
    pub async fn start(
        name: &str,
        key: PairKey,
        discovery_port: u16,
        interface: Ipv4Addr,
        services: Vec<String>,
    ) -> io::Result<Self> {
        Self::start_as(
            name,
            Uuid::new_v4().simple().to_string(),
            key,
            discovery_port,
            interface,
            services,
        )
        .await
    }

    pub async fn start_as(
        name: &str,
        instance_id: String,
        key: PairKey,
        discovery_port: u16,
        interface: Ipv4Addr,
        services: Vec<String>,
    ) -> io::Result<Self> {
        if instance_id.trim().is_empty() || instance_id.trim() != instance_id {
            return Err(invalid());
        }
        let mut listener =
            PeerListener::bind(name, key, discovery_port, interface, services).await?;
        listener.instance_id = instance_id;
        let listener = Arc::new(listener);
        listener.announce(false).await?;
        let (stop, shutdown) = oneshot::channel();
        let (published, peers) = watch::channel(Vec::new());
        let discovery = tokio::spawn(discovery_loop(Arc::clone(&listener), published, shutdown));
        Ok(Self {
            listener,
            peers,
            stop: Some(stop),
            discovery: Some(discovery),
        })
    }

    pub fn peers(&self) -> watch::Receiver<Vec<DiscoveredPeer>> {
        self.peers.clone()
    }

    pub fn dialer(&self) -> PeerDialer {
        PeerDialer {
            listener: Arc::downgrade(&self.listener),
            peers: self.peers(),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.listener.instance_id
    }

    pub(crate) fn name(&self) -> &str {
        &self.listener.name
    }

    pub async fn connect(&self, name: &str) -> io::Result<PeerChannel> {
        self.listener.connect(&self.resolve(name)?).await
    }

    fn resolve(&self, name: &str) -> io::Result<DiscoveredPeer> {
        resolve_peer(&self.peers.borrow(), name)
    }

    pub async fn accept(&self) -> io::Result<PeerChannel> {
        self.listener.accept().await
    }

    pub(crate) async fn accept_socket(&self) -> io::Result<TcpStream> {
        self.listener
            .listener
            .accept()
            .await
            .map(|(socket, _)| socket)
    }

    pub(crate) async fn authenticate(&self, socket: TcpStream) -> io::Result<PeerChannel> {
        PeerChannel::accept(socket, &self.listener.key).await
    }

    pub async fn invoke_rpc(
        &self,
        target: &str,
        topic: &str,
        payload: serde_json::Value,
        on_event: impl FnMut(&str, &serde_json::Value),
    ) -> io::Result<RpcResponse> {
        self.invoke_rpc_request(
            RpcRequest {
                correlation_id: Uuid::new_v4().simple().to_string(),
                caller_node: self.listener.name.clone(),
                target_node: target.into(),
                topic: topic.into(),
                payload,
                trace_id: Uuid::new_v4().simple().to_string(),
                hop_count: 1,
            },
            on_event,
        )
        .await
    }

    pub(crate) async fn invoke_rpc_request(
        &self,
        mut request: RpcRequest,
        mut on_event: impl FnMut(&str, &serde_json::Value),
    ) -> io::Result<RpcResponse> {
        let peer = self.resolve(&request.target_node)?;
        let mut channel = self.listener.connect(&peer).await?;
        let id = Uuid::new_v4().simple().to_string();
        request.correlation_id.clone_from(&id);
        request.caller_node.clone_from(&self.listener.name);
        request.target_node = peer.name;
        channel.send(Envelope::new(RPC_REQUEST, &request)?).await?;
        while let Some(envelope) = channel.receive().await? {
            if envelope.payload["correlationId"] != id {
                return Err(invalid());
            }
            match envelope.kind.as_str() {
                RPC_RESPONSE => return envelope.decode().map_err(Into::into),
                "rpc_event" => {
                    let event = envelope.payload["eventName"].as_str().ok_or_else(invalid)?;
                    on_event(event, &envelope.payload["payload"]);
                }
                _ => return Err(invalid()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Peer closed before the RPC response.",
        ))
    }

    pub async fn shutdown(mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(discovery) = self.discovery.take() {
            discovery.await.map_err(io::Error::other)??;
        }
        Ok(())
    }

    pub async fn run_task<F: std::future::Future<Output = RemoteApprovalAnswer>>(
        &self,
        mut task: TaskDispatch,
        mut approve: impl FnMut(TaskApprovalRequest) -> F,
        mut tool_started: impl FnMut(&str),
    ) -> io::Result<TaskComplete> {
        let peer = self.resolve(&task.target_node)?;
        let mut channel = self.listener.connect(&peer).await?;
        task.caller_node.clone_from(&self.listener.name);
        task.target_node = peer.name;
        if task.task_id.is_empty() {
            task.task_id = Uuid::new_v4().simple().to_string();
        }
        channel.send(Envelope::new(TASK_DISPATCH, &task)?).await?;
        while let Some(envelope) = channel.receive().await? {
            if envelope.payload["taskId"] != task.task_id {
                return Err(invalid());
            }
            match envelope.kind.as_str() {
                TASK_COMPLETE => return envelope.decode().map_err(Into::into),
                TASK_APPROVAL_REQUEST => {
                    let request: TaskApprovalRequest = envelope.decode()?;
                    let approval_id = request.approval_id.clone();
                    if approval_id.is_empty() {
                        return Err(invalid());
                    }
                    let answer = approve(request).await;
                    channel
                        .send(Envelope::new(
                            TASK_APPROVAL_RESPONSE,
                            &TaskApprovalResponse {
                                task_id: task.task_id.clone(),
                                approval_id,
                                answer,
                            },
                        )?)
                        .await?;
                }
                "task_tool_started" => {
                    let tool = envelope.payload["toolName"].as_str().ok_or_else(invalid)?;
                    tool_started(tool);
                }
                _ => return Err(invalid()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Peer closed before the task completed.",
        ))
    }
}

fn resolve_peer(peers: &[DiscoveredPeer], name: &str) -> io::Result<DiscoveredPeer> {
    let mut matching = peers
        .iter()
        .filter(|peer| peer.name.eq_ignore_ascii_case(name) || peer.instance_id == name);
    let peer = matching
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Peer is not online."))?;
    if matching.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Multiple peers have this name. Use the instance ID.",
        ));
    }
    Ok(peer.clone())
}

async fn discovery_loop(
    listener: Arc<PeerListener>,
    published: watch::Sender<Vec<DiscoveredPeer>>,
    mut shutdown: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut active = BTreeMap::<String, (DiscoveredPeer, Instant)>::new();
    let mut beacons = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = &mut shutdown => return listener.announce(true).await,
            _ = beacons.tick() => {
                listener.announce(false).await?;
                active.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(8));
            }
            result = listener.discover() => {
                let peer = result?;
                if peer.leaving {
                    active.remove(&peer.instance_id);
                } else {
                    active.insert(peer.instance_id.clone(), (peer, Instant::now()));
                }
            }
        }
        let peers = active
            .values()
            .map(|(peer, _)| peer.clone())
            .collect::<Vec<_>>();
        published.send_if_modified(|known| {
            if *known == peers {
                return false;
            }
            *known = peers;
            true
        });
    }
}

pub struct PeerListener {
    key: PairKey,
    listener: TcpListener,
    receiver: UdpSocket,
    sender: UdpSocket,
    port: u16,
    instance_id: String,
    name: String,
    services: Vec<String>,
    interface: Ipv4Addr,
}

impl PeerListener {
    pub async fn bind(
        name: &str,
        key: PairKey,
        discovery_port: u16,
        interface: Ipv4Addr,
        services: Vec<String>,
    ) -> io::Result<Self> {
        if name.trim().is_empty() || discovery_port == 0 {
            return Err(invalid());
        }
        let listener = TcpListener::bind((interface, 0)).await?;
        let receiver = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        receiver.set_reuse_address(true)?;
        receiver.set_nonblocking(true)?;
        receiver.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, discovery_port).into())?;
        receiver.join_multicast_v4(&MULTICAST, &interface)?;
        let sender = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sender.set_nonblocking(true)?;
        sender.set_multicast_if_v4(&interface)?;
        sender.set_multicast_loop_v4(true)?;
        sender.bind(&SocketAddrV4::new(interface, 0).into())?;
        Ok(Self {
            key,
            listener,
            receiver: UdpSocket::from_std(receiver.into())?,
            sender: UdpSocket::from_std(sender.into())?,
            port: discovery_port,
            instance_id: Uuid::new_v4().simple().to_string(),
            name: name.trim().into(),
            services,
            interface,
        })
    }

    pub async fn announce(&self, leaving: bool) -> io::Result<()> {
        let mut beacon = Beacon {
            version: 1,
            group_id: self.key.group.clone(),
            instance_id: self.instance_id.clone(),
            node_name: self.name.clone(),
            tcp_port: self.listener.local_addr()?.port(),
            leaving,
            mac: String::new(),
            services: Some(self.services.clone()),
            os_description: None,
        };
        beacon.mac = STANDARD.encode(
            hmac(&self.key.discovery, &[beacon.canonical().as_bytes()])
                .finalize()
                .into_bytes(),
        );
        let payload = serde_json::to_vec(&beacon)?;
        self.sender
            .send_to(&payload, (MULTICAST, self.port))
            .await?;
        Ok(())
    }

    pub async fn discover(&self) -> io::Result<DiscoveredPeer> {
        let mut bytes = [0; 8192];
        loop {
            let (length, from) = self.receiver.recv_from(&mut bytes).await?;
            if self.interface.is_loopback() && !from.ip().is_loopback() {
                continue;
            }
            let Ok(beacon) = serde_json::from_slice::<Beacon>(&bytes[..length]) else {
                continue;
            };
            if beacon.version != 1
                || beacon.group_id != self.key.group
                || beacon.instance_id == self.instance_id
                || beacon.instance_id.is_empty()
                || beacon.node_name.trim().is_empty()
                || beacon.tcp_port == 0
            {
                continue;
            }
            let Ok(tag) = STANDARD.decode(&beacon.mac) else {
                continue;
            };
            if hmac(&self.key.discovery, &[beacon.canonical().as_bytes()])
                .verify_slice(&tag)
                .is_err()
            {
                continue;
            }
            return Ok(DiscoveredPeer {
                instance_id: beacon.instance_id,
                name: beacon.node_name.trim().into(),
                address: SocketAddr::new(from.ip(), beacon.tcp_port),
                leaving: beacon.leaving,
                services: beacon.services.unwrap_or_else(|| vec!["agent.task".into()]),
            });
        }
    }

    pub async fn connect(&self, peer: &DiscoveredPeer) -> io::Result<PeerChannel> {
        if peer.leaving {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Peer is leaving.",
            ));
        }
        PeerChannel::connect(peer.address, &self.key).await
    }

    pub async fn accept(&self) -> io::Result<PeerChannel> {
        let (stream, _) = self.listener.accept().await?;
        PeerChannel::accept(stream, &self.key).await
    }
}
