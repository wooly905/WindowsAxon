use super::*;
use crate::protocol::{Register, Registered, encode_binary_chunk};
use futures_util::FutureExt;
use std::collections::{BTreeMap, VecDeque};

/// Sends one segmented file over the negotiated Hub data lanes.
pub struct HubLanes<'a> {
    control: &'a mut HubConnection,
    lanes: Vec<HubConnection>,
    streams: BTreeMap<Uuid, usize>,
    pending_offers: VecDeque<Envelope>,
}

impl<'a> HubLanes<'a> {
    pub async fn attach(
        control: &'a mut HubConnection,
        endpoint: &str,
        token: Option<&str>,
        identity: &Register,
        registration: &Registered,
        target: &str,
    ) -> io::Result<Self> {
        let has_lanes = registration
            .features
            .as_ref()
            .is_some_and(|features| features.iter().any(|feature| feature == "stream-lanes"));
        let binary = registration
            .presence
            .peer_infos
            .as_ref()
            .is_some_and(|peers| {
                peers.iter().any(|peer| {
                    peer.display_name.eq_ignore_ascii_case(target)
                        && peer
                            .capabilities
                            .services
                            .iter()
                            .any(|service| service == "mesh.binary-streams")
                })
            });
        if !has_lanes || !binary {
            return Ok(Self {
                control,
                lanes: Vec::new(),
                streams: BTreeMap::new(),
                pending_offers: VecDeque::new(),
            });
        }
        let id = identity
            .node_id
            .as_deref()
            .ok_or_else(|| invalid("Hub lanes need a registered node ID."))?;
        let lanes = futures_util::future::try_join_all((1..=SEGMENTS as u8).map(|lane| {
            HubConnection::attach_lane(endpoint, token, &registration.node_name, id, lane)
        }))
        .await
        .map_err(io::Error::other)?;
        Ok(Self {
            control,
            lanes,
            streams: BTreeMap::new(),
            pending_offers: VecDeque::new(),
        })
    }

    fn lane_for(&self, frame: &Envelope) -> Option<usize> {
        let stream = Uuid::parse_str(frame.payload["streamId"].as_str()?).ok()?;
        self.streams.get(&stream).copied()
    }

    pub fn lane_count(&self) -> usize {
        self.lanes.len()
    }
}

impl TransferChannel for HubLanes<'_> {
    async fn send(&mut self, frame: Envelope) -> io::Result<()> {
        if frame.kind == "stream_open"
            && let Some(index) = frame.payload["metadata"]["segmentIndex"].as_u64()
            && !frame.payload["metadata"]["transferId"].is_null()
        {
            let id = frame.payload["streamId"]
                .as_str()
                .ok_or_else(|| invalid("Missing stream ID."))?;
            let id = Uuid::parse_str(id).map_err(io::Error::other)?;
            let index = usize::try_from(index).map_err(io::Error::other)?;
            if index >= SEGMENTS as usize || self.streams.insert(id, index).is_some() {
                return Err(invalid("Invalid Hub lane assignment."));
            }
        }
        TransferChannel::send(self.control, frame).await
    }

    async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        loop {
            if self.streams.is_empty()
                && let Some(offer) = self.pending_offers.pop_front()
            {
                return Ok(Some(offer));
            }
            let frames = std::iter::once(&mut *self.control)
                .chain(self.lanes.iter_mut())
                .map(|connection| TransferChannel::receive(connection).boxed());
            let (result, _, remaining) = futures_util::future::select_all(frames).await;
            drop(remaining);
            let Some(frame) = result? else {
                return Ok(None);
            };
            if !self.streams.is_empty() && frame.kind == "stream_open" {
                // The peer can offer its next file before all segment receipts arrive.
                if self.pending_offers.len() >= 16 {
                    return Err(invalid("Too many pending file offers."));
                }
                self.pending_offers.push_back(frame);
                continue;
            }
            if (frame.kind == "stream_close"
                || (frame.kind == "stream_accept" && frame.payload["accepted"] == false))
                && let Some(id) = frame.payload["streamId"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
            {
                self.streams.remove(&id);
            }
            return Ok(Some(frame));
        }
    }

    async fn send_batch(&mut self, frames: Vec<Envelope>) -> io::Result<()> {
        if self.lanes.is_empty() {
            return TransferChannel::send_batch(self.control, frames).await;
        }
        let mut pending = BTreeMap::new();
        for frame in frames {
            let lane = self
                .lane_for(&frame)
                .ok_or_else(|| invalid("Unknown Hub segment lane."))?;
            if pending.insert(lane, frame).is_some() {
                return Err(invalid("Duplicate segment lane in send batch."));
            }
        }
        let writes = self
            .lanes
            .iter_mut()
            .enumerate()
            .filter_map(|(index, lane)| {
                pending.remove(&index).map(|frame| async move {
                    if frame.kind == "stream_chunk" {
                        let chunk: Chunk = decode(frame)?;
                        let id = Uuid::parse_str(&chunk.stream_id).map_err(io::Error::other)?;
                        let sequence = i64::try_from(chunk.sequence).map_err(io::Error::other)?;
                        let bytes = STANDARD
                            .decode(chunk.data_base64)
                            .map_err(io::Error::other)?;
                        lane.send_binary(encode_binary_chunk(id, sequence, &bytes).into())
                            .await
                            .map_err(io::Error::other)
                    } else {
                        TransferChannel::send(lane, frame).await
                    }
                })
            });
        futures_util::future::try_join_all(writes).await?;
        Ok(())
    }
}
