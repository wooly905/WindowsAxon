use super::lanes::Lanes;
use octopus_mesh::{
    file_transfer::TransferChannel,
    protocol::{Envelope, RPC_REQUEST, RPC_RESPONSE, RpcRequest, RpcResponse},
};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const MAX_STREAMS: usize = 16;
const MAX_RPCS: usize = 32;
type Replies = Arc<Mutex<HashMap<String, oneshot::Sender<RpcResponse>>>>;
type GroupKey = (String, Uuid);

#[derive(Clone)]
pub(crate) struct HubFiles {
    writes: mpsc::Sender<Write>,
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<Envelope>>>>,
    replies: Replies,
    groups: Arc<Mutex<HashMap<GroupKey, mpsc::WeakSender<Envelope>>>>,
    lanes: Option<Lanes>,
}

pub(crate) struct Write {
    pub frame: Envelope,
    pub written: Option<oneshot::Sender<()>>,
}

pub(crate) struct HubWrites {
    incoming: mpsc::Receiver<Write>,
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<Envelope>>>>,
    replies: Replies,
}

impl HubWrites {
    pub(crate) async fn recv(&mut self) -> Option<Write> {
        self.incoming.recv().await
    }
}

impl Drop for HubWrites {
    fn drop(&mut self) {
        self.routes.lock().unwrap().clear();
        self.replies.lock().unwrap().clear();
    }
}

pub(crate) struct HubFileStream {
    hub: HubFiles,
    incoming: mpsc::Receiver<Envelope>,
    receiver: Option<mpsc::Sender<Envelope>>,
    owner: mpsc::WeakSender<Envelope>,
    group: Option<GroupKey>,
    lane: HashMap<String, usize>,
    binary: bool,
    inbound: bool,
    finished: HashSet<String>,
}

pub(crate) enum Opened {
    Started(HubFileStream),
    Joined(Delivery),
}

pub(crate) enum Delivery {
    Unmatched(Envelope),
    Delivered,
    Blocked(mpsc::Sender<Envelope>, Envelope),
    Failed(Envelope),
}

impl HubFiles {
    pub(crate) fn new(lanes: Option<Lanes>) -> (Self, HubWrites) {
        let (writes, queued) = mpsc::channel(MAX_STREAMS);
        let routes = Arc::new(Mutex::new(HashMap::new()));
        let replies = Arc::default();
        (
            Self {
                writes,
                routes: routes.clone(),
                replies: Arc::clone(&replies),
                groups: Arc::default(),
                lanes,
            },
            HubWrites {
                incoming: queued,
                routes,
                replies,
            },
        )
    }

    pub(crate) fn outbound(&self) -> HubFileStream {
        HubFileStream::new(self.clone(), false, false)
    }

    pub(crate) fn segmented(&self, binary: bool) -> HubFileStream {
        HubFileStream::new(self.clone(), false, binary && self.lanes.is_some())
    }

    pub(crate) fn inbound(&self, open: &Envelope) -> io::Result<Opened> {
        let id = stream_id(open)?;
        let group = if open.payload["metadata"]["transferId"].is_null() {
            None
        } else {
            let caller = open.payload["callerNode"]
                .as_str()
                .filter(|caller| !caller.is_empty() && caller.len() <= 256)
                .ok_or_else(|| io::Error::other("Invalid file sender."))?;
            let transfer = open.payload["metadata"]["transferId"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| io::Error::other("Invalid segmented transfer ID."))?;
            Some((caller.to_lowercase(), transfer))
        };
        let mut groups = self.groups.lock().unwrap();
        if let Some(owner) = group
            .as_ref()
            .and_then(|key| groups.get(key))
            .and_then(|owner| owner.upgrade())
        {
            self.bind(id, owner.clone())?;
            return Ok(Opened::Joined(self.forward(id, owner, open.clone())));
        }
        let mut stream = HubFileStream::new(self.clone(), true, false);
        stream.bind(id)?;
        if let Some(key) = &group {
            groups.insert(key.clone(), stream.owner.clone());
        }
        drop(groups);
        stream.group = group;
        Ok(Opened::Started(stream))
    }

    fn bind(&self, id: &str, owner: mpsc::Sender<Envelope>) -> io::Result<()> {
        let mut routes = self.routes.lock().unwrap();
        if routes.len() >= MAX_STREAMS || routes.contains_key(id) {
            return Err(io::Error::other(
                "Duplicate file stream or too many active file streams.",
            ));
        }
        routes.insert(id.into(), owner);
        Ok(())
    }

    /// Route an existing file stream frame. An unmatched open is handled by the Hub loop.
    pub(crate) fn deliver(&self, frame: Envelope) -> Delivery {
        if frame.kind == RPC_RESPONSE {
            if let Ok(response) = frame.decode::<RpcResponse>()
                && let Some(sender) = self
                    .replies
                    .lock()
                    .unwrap()
                    .remove(&response.correlation_id)
            {
                let _ = sender.send(response);
            }
            return Delivery::Delivered;
        }
        if !matches!(
            frame.kind.as_str(),
            "stream_accept" | "stream_chunk" | "stream_close"
        ) {
            return Delivery::Unmatched(frame);
        }
        let Some(id) = frame.payload["streamId"].as_str() else {
            return Delivery::Unmatched(frame);
        };
        let route = self.routes.lock().unwrap().get(id).cloned();
        let Some(route) = route else {
            return Delivery::Delivered;
        };
        let id = id.to_owned();
        self.forward(&id, route, frame)
    }

    fn forward(&self, id: &str, route: mpsc::Sender<Envelope>, frame: Envelope) -> Delivery {
        match route.try_send(frame) {
            Ok(()) => Delivery::Delivered,
            Err(mpsc::error::TrySendError::Full(frame)) => Delivery::Blocked(route, frame),
            Err(mpsc::error::TrySendError::Closed(_)) => self
                .stalled_id(&route, id)
                .map_or(Delivery::Delivered, Delivery::Failed),
        }
    }

    pub(crate) fn stalled(
        &self,
        route: &mpsc::Sender<Envelope>,
        frame: &Envelope,
    ) -> Option<Envelope> {
        let id = frame.payload["streamId"].as_str()?;
        self.stalled_id(route, id)
    }

    fn stalled_id(&self, route: &mpsc::Sender<Envelope>, id: &str) -> Option<Envelope> {
        let mut routes = self.routes.lock().unwrap();
        if routes
            .get(id)
            .is_some_and(|current| current.same_channel(route))
        {
            routes.remove(id);
            return Some(failure(id, "File stream receiver stopped consuming data."));
        }
        None
    }

    pub(crate) async fn rpc(&self, request: RpcRequest) -> io::Result<RpcResponse> {
        let (sender, reply) = oneshot::channel();
        let mut ticket = RpcTicket {
            id: request.correlation_id.clone(),
            replies: Arc::clone(&self.replies),
        };
        {
            let mut pending = self.replies.lock().unwrap();
            if pending.len() >= MAX_RPCS || pending.contains_key(&ticket.id) {
                ticket.id.clear();
                return Err(io::Error::other("Too many active Hub RPC requests."));
            }
            pending.insert(ticket.id.clone(), sender);
        }
        self.write(Envelope::new(RPC_REQUEST, &request)?).await?;
        reply.await.map_err(|_| disconnected())
    }

    pub(crate) async fn write(&self, frame: Envelope) -> io::Result<()> {
        let (written, completed) = oneshot::channel();
        self.writes
            .send(Write {
                frame,
                written: Some(written),
            })
            .await
            .map_err(|_| disconnected())?;
        completed.await.map_err(|_| disconnected())
    }

    fn fail(&self, id: &str, error: &str) {
        let write = Write {
            frame: failure(id, error),
            written: None,
        };
        if let Err(mpsc::error::TrySendError::Full(write)) = self.writes.try_send(write)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let writes = self.writes.clone();
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(1), writes.send(write)).await;
            });
        }
    }
}

struct RpcTicket {
    id: String,
    replies: Replies,
}

impl Drop for RpcTicket {
    fn drop(&mut self) {
        self.replies.lock().unwrap().remove(&self.id);
    }
}

impl HubFileStream {
    fn new(hub: HubFiles, inbound: bool, binary: bool) -> Self {
        let (receiver, incoming) = mpsc::channel(MAX_STREAMS);
        Self {
            hub,
            incoming,
            owner: receiver.downgrade(),
            receiver: Some(receiver),
            inbound,
            group: None,
            lane: HashMap::new(),
            binary,
            finished: HashSet::new(),
        }
    }

    fn bind(&mut self, id: &str) -> io::Result<()> {
        let receiver = self
            .receiver
            .take()
            .or_else(|| self.owner.upgrade())
            .ok_or_else(disconnected)?;
        self.hub.bind(id, receiver)
    }
}

impl TransferChannel for HubFileStream {
    async fn send(&mut self, frame: Envelope) -> io::Result<()> {
        let id = stream_id(&frame)?.to_owned();
        if frame.kind == "stream_open" && !self.inbound {
            self.bind(&id)?;
            if self.binary
                && !frame.payload["metadata"]["transferId"].is_null()
                && let Some(index) = frame.payload["metadata"]["segmentIndex"]
                    .as_u64()
                    .filter(|index| *index < 8)
            {
                self.lane.insert(id.clone(), index as usize);
            }
        } else if !self.owner.upgrade().is_some_and(|owner| {
            self.hub
                .routes
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|route| route.same_channel(&owner))
        }) {
            return Err(disconnected());
        }
        let final_reply = match frame.kind.as_str() {
            "stream_accept" => frame.payload["accepted"] == false,
            "stream_close" => self.inbound || frame.payload["success"] == false,
            _ => false,
        };
        if let Some(lane) = self.lane.get(&id)
            && frame.kind == "stream_close"
            && let Some(lanes) = &self.hub.lanes
        {
            lanes.send(*lane, frame).await?;
        } else {
            self.hub.write(frame).await?;
        }
        if final_reply {
            self.finished.insert(id);
        }
        Ok(())
    }

    async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        let frame = self.incoming.recv().await;
        if let Some(frame) = &frame
            && match frame.kind.as_str() {
                "stream_accept" => frame.payload["accepted"] == false,
                "stream_close" => !self.inbound || frame.payload["success"] == false,
                _ => false,
            }
            && let Ok(id) = stream_id(frame)
        {
            self.finished.insert(id.into());
        }
        Ok(frame)
    }

    async fn send_batch(&mut self, frames: Vec<Envelope>) -> io::Result<()> {
        if self.binary {
            let lanes = self.hub.lanes.as_ref().expect("negotiated binary lanes");
            let sends = frames.into_iter().map(|frame| {
                let index = stream_id(&frame)
                    .ok()
                    .and_then(|id| self.lane.get(id))
                    .copied();
                async move {
                    lanes
                        .send(
                            index.ok_or_else(|| io::Error::other("Unknown Hub data lane."))?,
                            frame,
                        )
                        .await
                }
            });
            futures_util::future::try_join_all(sends).await?;
        } else {
            for frame in frames {
                self.send(frame).await?;
            }
        }
        Ok(())
    }
}

impl Drop for HubFileStream {
    fn drop(&mut self) {
        if let Some(group) = &self.group {
            self.hub.groups.lock().unwrap().remove(group);
        }
        if let Some(owner) = self.owner.upgrade() {
            let mut routes = self.hub.routes.lock().unwrap();
            routes.retain(|id, sender| {
                if !sender.same_channel(&owner) {
                    return true;
                }
                if !self.finished.contains(id) {
                    self.hub.fail(id, "File transfer cancelled.");
                }
                false
            });
        }
    }
}

fn failure(id: &str, error: &str) -> Envelope {
    Envelope {
        kind: "stream_close".into(),
        payload: json!({"streamId": id, "success": false, "metadata": {}, "error": error}),
    }
}

fn stream_id(envelope: &Envelope) -> io::Result<&str> {
    envelope.payload["streamId"]
        .as_str()
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or_else(|| io::Error::other("Invalid Hub file stream ID."))
}

fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "The Hub disconnected during file transfer.",
    )
}
