use base64::{Engine, engine::general_purpose::STANDARD};
use octopus_mesh::{
    central::{Frame, HubConnection},
    protocol::{Envelope, decode_binary_chunk, encode_binary_chunk},
};
use serde_json::json;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};
use uuid::Uuid;

const LANES: u8 = 8;
type Outgoing = (Frame, oneshot::Sender<()>);

#[derive(Clone)]
pub(crate) struct Lanes(Arc<[mpsc::Sender<Outgoing>]>);

pub(crate) struct Readers {
    incoming: mpsc::Receiver<io::Result<Envelope>>,
    _tasks: JoinSet<()>,
}

impl Readers {
    pub(crate) async fn read(&mut self) -> io::Result<Envelope> {
        self.incoming.recv().await.ok_or_else(disconnected)?
    }
}

impl Lanes {
    pub(crate) async fn attach(
        url: &str,
        token: Option<&str>,
        name: &str,
        id: &str,
    ) -> io::Result<(Self, Readers)> {
        let sockets = futures_util::future::try_join_all(
            (1..=LANES).map(|lane| HubConnection::attach_lane(url, token, name, id, lane)),
        )
        .await
        .map_err(io::Error::other)?;
        let (deliver, incoming) = mpsc::channel(24);
        let mut tasks = JoinSet::new();
        let mut lanes = Vec::with_capacity(LANES as usize);
        for socket in sockets {
            let (send, frames) = mpsc::channel(8);
            lanes.push(send);
            let deliver = deliver.clone();
            tasks.spawn(async move {
                if let Err(error) = run(socket, frames, &deliver).await {
                    let _ = deliver.send(Err(error)).await;
                }
            });
        }
        Ok((
            Self(lanes.into()),
            Readers {
                incoming,
                _tasks: tasks,
            },
        ))
    }

    pub(crate) async fn send(&self, lane: usize, frame: Envelope) -> io::Result<()> {
        let output = self
            .0
            .get(lane)
            .ok_or_else(|| io::Error::other("Invalid Hub lane."))?;
        let frame = if frame.kind == "stream_chunk" {
            let id = frame.payload["streamId"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| io::Error::other("Invalid binary stream ID."))?;
            let sequence = frame.payload["sequence"]
                .as_i64()
                .ok_or_else(|| io::Error::other("Invalid binary stream sequence."))?;
            let payload = STANDARD
                .decode(frame.payload["dataBase64"].as_str().unwrap_or_default())
                .map_err(io::Error::other)?;
            Frame::Binary(encode_binary_chunk(id, sequence, &payload).into())
        } else {
            Frame::Envelope(frame)
        };
        let (sent, reply) = oneshot::channel();
        output
            .send((frame, sent))
            .await
            .map_err(|_| disconnected())?;
        reply.await.map_err(|_| disconnected())
    }
}

async fn run(
    mut socket: HubConnection,
    mut outgoing: mpsc::Receiver<Outgoing>,
    deliver: &mpsc::Sender<io::Result<Envelope>>,
) -> io::Result<()> {
    loop {
        tokio::select! {
            frame = socket.receive() => {
                let frame = frame.map_err(io::Error::other)?.ok_or_else(disconnected)?;
                deliver.send(wire_message(frame)).await.map_err(|_| disconnected())?;
            }
            next = outgoing.recv() => {
                let Some((frame, sent)) = next else { return Ok(()); };
                if sent.is_closed() { continue; }
                timeout(Duration::from_secs(45), async {
                    match frame {
                        Frame::Envelope(envelope) => socket.send(envelope).await,
                        Frame::Binary(bytes) => socket.send_binary(bytes).await,
                    }
                }).await.map_err(io::Error::other)?.map_err(io::Error::other)?;
                let _ = sent.send(());
            }
        }
    }
}

pub(crate) fn wire_message(frame: Frame) -> io::Result<Envelope> {
    match frame {
        Frame::Envelope(frame) => Ok(frame),
        Frame::Binary(bytes) => {
            let (id, sequence, data) = decode_binary_chunk(&bytes)
                .ok_or_else(|| io::Error::other("Invalid binary stream frame."))?;
            Ok(Envelope::new(
                "stream_chunk",
                &json!({"streamId": id, "sequence": sequence, "dataBase64": STANDARD.encode(data)}),
            )?)
        }
    }
}

fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "The Hub data lane disconnected.",
    )
}
