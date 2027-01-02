use super::*;
use crate::peer::{PeerDialer, PeerNode, PeerWriter};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};
use tokio::{sync::mpsc, task::JoinSet};

/// Multiplexes the per-stream P2P connections for one file transfer.
pub struct P2pTransfer<'a> {
    connections: Connections<'a>,
    streams: BTreeMap<String, (PeerWriter, bool)>,
    sender: mpsc::Sender<io::Result<Envelope>>,
    incoming: mpsc::Receiver<io::Result<Envelope>>,
    readers: JoinSet<()>,
}

enum Connections<'a> {
    Outbound(PeerDialer, String),
    Listener(&'a PeerNode),
    Group(mpsc::Receiver<(Envelope, PeerChannel)>),
}

type Pending = mpsc::Sender<(Envelope, PeerChannel)>;
type Groups = HashMap<(String, Uuid), Pending>;

#[derive(Clone, Default)]
pub struct P2pTransfers(Arc<Mutex<Groups>>);

impl P2pTransfers {
    pub async fn receive(
        &self,
        mut channel: PeerChannel,
        open: Envelope,
        inbox: &Path,
    ) -> io::Result<()> {
        if open.payload["topic"] != FILE_TRANSFER
            || open.payload["metadata"]["transferId"].is_null()
        {
            return receive_inbox_stream(&mut channel, open, inbox).await;
        }
        let key = || {
            let caller = open.payload["callerNode"]
                .as_str()
                .filter(|caller| !caller.is_empty() && caller.len() <= 256)?;
            let id = Uuid::parse_str(open.payload["metadata"]["transferId"].as_str()?).ok()?;
            Some((caller.to_lowercase(), id))
        };
        let valid_stream = open.payload["streamId"]
            .as_str()
            .filter(|id| Uuid::parse_str(id).is_ok());
        let key = key()
            .filter(|_| valid_stream.is_some())
            .ok_or_else(|| invalid("Invalid segmented file offer."))?;
        let (sender, receiver) = mpsc::channel(16);
        let existing = {
            let mut pending = self.0.lock().unwrap();
            if let Some(existing) = pending.get(&key) {
                Ok(Some(existing.clone()))
            } else if pending.len() < 8 {
                pending.insert(key.clone(), sender);
                Ok(None)
            } else {
                Err(())
            }
        };
        let Ok(existing) = existing else {
            return send(&mut channel, "stream_accept",
                &json!({"streamId": valid_stream, "accepted": false, "metadata": {}, "error": "Too many active file transfers."})).await;
        };
        if let Some(existing) = existing {
            return match existing.try_send((open, channel)) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let (open, mut channel) = error.into_inner();
                    send(&mut channel, "stream_accept", &json!({"streamId": open.payload["streamId"], "accepted": false,
                        "metadata": {}, "error": "The file transfer cannot accept another segment."})).await
                }
            };
        }
        let _active = Active { groups: self, key };
        let mut group = P2pTransfer::new(Connections::Group(receiver));
        group.attach(valid_stream.unwrap().into(), channel)?;
        receive_into_inbox(&mut group, open, inbox)
            .await
            .map(|_| ())
    }
}

struct Active<'a> {
    groups: &'a P2pTransfers,
    key: (String, Uuid),
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.groups.0.lock().unwrap().remove(&self.key);
    }
}

impl<'a> P2pTransfer<'a> {
    pub fn outbound(node: &'a PeerNode, remote: &str) -> Self {
        Self::new(Connections::Outbound(node.dialer(), remote.into()))
    }
    pub fn dial(dialer: PeerDialer, remote: &str) -> P2pTransfer<'static> {
        P2pTransfer::new(Connections::Outbound(dialer, remote.into()))
    }
    pub fn inbound(node: &'a PeerNode) -> Self {
        Self::new(Connections::Listener(node))
    }

    fn new(connections: Connections<'a>) -> Self {
        let (sender, incoming) = mpsc::channel(24);
        Self {
            connections,
            streams: BTreeMap::new(),
            sender,
            incoming,
            readers: JoinSet::new(),
        }
    }

    fn attach(&mut self, id: String, channel: PeerChannel) -> io::Result<()> {
        if self.streams.contains_key(&id) || self.streams.len() >= 16 {
            return Err(invalid("Duplicate or excessive P2P file stream."));
        }
        let (mut reader, writer) = channel.split();
        self.streams.insert(id.clone(), (writer, false));
        let sender = self.sender.clone();
        self.readers.spawn(async move {
            loop {
                let envelope = match reader.receive().await {
                    Ok(Some(envelope)) if envelope.payload["streamId"] == id => envelope,
                    _ => {
                        let failure = Envelope::new(
                            "stream_close",
                            &json!({"streamId":id,"success":false,
                            "metadata":{},"error":"Peer closed the file stream."}),
                        )
                        .map_err(Into::into);
                        let _ = sender.send(failure).await;
                        break;
                    }
                };
                let finished = envelope.kind == "stream_close"
                    || (envelope.kind == "stream_accept" && envelope.payload["accepted"] == false);
                if sender.send(Ok(envelope)).await.is_err() || finished {
                    break;
                }
            }
        });
        Ok(())
    }
}

impl TransferChannel for P2pTransfer<'_> {
    async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
        let id = envelope.payload["streamId"]
            .as_str()
            .ok_or_else(|| invalid("Missing file stream ID."))?
            .to_owned();
        if envelope.kind == "stream_open" {
            let Connections::Outbound(dialer, remote) = &self.connections else {
                return Err(invalid("Inbound file transfer cannot open a stream."));
            };
            let mut channel = dialer.connect(remote).await?;
            channel.send(envelope).await?;
            return self.attach(id, channel);
        }
        let final_reply = envelope.kind == "stream_close"
            || (envelope.kind == "stream_accept" && envelope.payload["accepted"] == false);
        let (writer, locally_closed) = self
            .streams
            .get_mut(&id)
            .ok_or_else(|| invalid("Unknown P2P file stream."))?;
        writer.send(envelope).await?;
        if final_reply {
            if !matches!(self.connections, Connections::Outbound(..)) {
                self.streams.remove(&id);
            } else {
                *locally_closed = true;
            }
        }
        Ok(())
    }

    async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        if matches!(self.connections, Connections::Outbound(..)) {
            let frame = self.incoming.recv().await.transpose()?;
            if let Some(frame) = &frame
                && frame.kind == "stream_close"
                && let Some(id) = frame.payload["streamId"].as_str()
                && self.streams.get(id).is_some_and(|(_, closed)| *closed)
            {
                self.streams.remove(id);
            }
            return Ok(frame);
        }
        tokio::select! {
            frame = self.incoming.recv() => frame.transpose(),
            incoming = accept_segment_connection(&mut self.connections) => {
                let (envelope, channel) = incoming?;
                if envelope.kind != "stream_open" { return Err(invalid("Expected P2P file stream open.")); }
                let id = envelope.payload["streamId"].as_str().ok_or_else(|| invalid("Missing file stream ID."))?.to_owned();
                self.attach(id, channel)?;
                Ok(Some(envelope))
            }
        }
    }

    async fn send_batch(&mut self, frames: Vec<Envelope>) -> io::Result<()> {
        let mut pending = BTreeMap::new();
        for frame in frames {
            let id = frame.payload["streamId"]
                .as_str()
                .ok_or_else(|| invalid("Missing file stream ID."))?
                .to_owned();
            if !self.streams.contains_key(&id) || pending.insert(id, frame).is_some() {
                return Err(invalid("Invalid segment send batch."));
            }
        }
        let writes = self
            .streams
            .iter_mut()
            .filter_map(|(id, (writer, closed))| {
                pending.remove(id).map(|frame| async move {
                    let final_reply = frame.kind == "stream_close";
                    writer.send(frame).await?;
                    *closed |= final_reply;
                    Ok::<_, io::Error>(())
                })
            });
        futures_util::future::try_join_all(writes).await?;
        Ok(())
    }
}

async fn accept_segment_connection(
    mode: &mut Connections<'_>,
) -> io::Result<(Envelope, PeerChannel)> {
    match mode {
        Connections::Listener(node) => {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut channel = node.authenticate(node.accept_socket().await?).await?;
                let frame = channel
                    .receive()
                    .await?
                    .ok_or_else(|| invalid("Peer closed before opening a file stream."))?;
                Ok((frame, channel))
            })
            .await?
        }
        Connections::Group(incoming) => incoming
            .recv()
            .await
            .ok_or_else(|| invalid("The file transfer closed.")),
        Connections::Outbound(..) => Err(invalid("Outbound file transfer cannot accept a stream.")),
    }
}
