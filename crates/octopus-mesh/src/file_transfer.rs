use crate::{
    central::{Frame, HubConnection},
    peer::PeerChannel,
    protocol::Envelope,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
};
use uuid::Uuid;
pub mod artifact;
mod hub_lanes;
mod p2p;
pub use hub_lanes::HubLanes;
pub use p2p::{P2pTransfer, P2pTransfers};

const CHUNK: usize = 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(45);
pub const FILE_TRANSFER: &str = "file.transfer";
pub const FILE_SEGMENTS: &str = "file.transfer.segments";
const TOPIC: &str = FILE_TRANSFER;
const SEGMENTS: u64 = 8;
const MIN_SEGMENTED: u64 = 16 * 1024 * 1024;

pub trait TransferChannel {
    fn send(&mut self, envelope: Envelope) -> impl Future<Output = io::Result<()>> + Send;
    fn receive(&mut self) -> impl Future<Output = io::Result<Option<Envelope>>> + Send;

    fn send_batch(&mut self, frames: Vec<Envelope>) -> impl Future<Output = io::Result<()>> + Send
    where
        Self: Send,
    {
        async move {
            for frame in frames {
                self.send(frame).await?;
            }
            Ok(())
        }
    }
}

impl TransferChannel for PeerChannel {
    async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
        PeerChannel::send(self, envelope).await
    }
    async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        PeerChannel::receive(self).await
    }
}

impl TransferChannel for HubConnection {
    async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
        HubConnection::send(self, envelope)
            .await
            .map_err(io::Error::other)
    }
    async fn receive(&mut self) -> io::Result<Option<Envelope>> {
        match HubConnection::receive(self)
            .await
            .map_err(io::Error::other)?
        {
            Some(Frame::Envelope(envelope)) => Ok(Some(envelope)),
            Some(Frame::Binary(bytes)) => {
                let (stream_id, sequence, bytes) = crate::protocol::decode_binary_chunk(&bytes)
                    .ok_or_else(|| invalid("Invalid binary stream frame."))?;
                let sequence = sequence
                    .try_into()
                    .map_err(|_| invalid("Invalid binary chunk sequence."))?;
                Ok(Some(Envelope::new(
                    "stream_chunk",
                    &Chunk {
                        stream_id,
                        sequence,
                        data_base64: STANDARD.encode(bytes),
                    },
                )?))
            }
            None => Ok(None),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    stream_id: String,
    caller_node: String,
    target_node: String,
    topic: String,
    metadata: Offer,
    trace_id: String,
    hop_count: i32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Offer {
    file_name: String,
    file_size: u64,
    destination_path: Option<String>,
    transfer_id: Option<String>,
    #[serde(flatten)]
    segment: Segment,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Segment {
    segment_index: usize,
    segment_count: usize,
    segment_offset: u64,
    segment_length: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    stream_id: String,
    sequence: u64,
    data_base64: String,
}

#[derive(Deserialize)]
struct Accepted {
    accepted: bool,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Close {
    success: bool,
    metadata: Value,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sent {
    bytes_sent: u64,
    sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub saved_path: PathBuf,
    pub bytes_received: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SentFile {
    pub target_node: String,
    pub file_name: String,
    pub bytes_transferred: u64,
    pub saved_path: PathBuf,
    pub sha256: String,
    pub trace_id: String,
}

pub async fn send_file(
    channel: &mut impl TransferChannel,
    caller: &str,
    target: &str,
    path: &Path,
) -> io::Result<Receipt> {
    let sent = send_file_to(channel, caller, target, path, None).await?;
    Ok(Receipt {
        saved_path: sent.saved_path,
        bytes_received: sent.bytes_transferred,
        sha256: sent.sha256,
    })
}

pub async fn send_file_to(
    channel: &mut impl TransferChannel,
    caller: &str,
    target: &str,
    path: &Path,
    destination: Option<&str>,
) -> io::Result<SentFile> {
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(invalid("Source is not a regular file."));
    }
    let mut file = File::open(path).await?;
    let metadata = file.metadata().await?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| safe_name(name))
        .ok_or_else(|| invalid("Invalid file name."))?;
    if !metadata.is_file() {
        return Err(invalid("Source is not a regular file."));
    }
    let id = Uuid::new_v4().simple().to_string();
    let trace_id = Uuid::new_v4().simple().to_string();
    send(
        channel,
        "stream_open",
        &Open {
            stream_id: id.clone(),
            caller_node: caller.into(),
            target_node: target.into(),
            topic: TOPIC.into(),
            metadata: Offer {
                file_name: file_name.into(),
                file_size: metadata.len(),
                destination_path: destination.map(str::to_owned),
                transfer_id: None,
                segment: Segment::default(),
            },
            trace_id: trace_id.clone(),
            hop_count: 1,
        },
    )
    .await?;
    let result = send_content(channel, &id, &mut file, metadata.len()).await;
    if let Err(error) = &result {
        failure(channel, &id, error).await;
    }
    result.map(|receipt| SentFile {
        target_node: target.into(),
        file_name: file_name.into(),
        bytes_transferred: receipt.bytes_received,
        saved_path: receipt.saved_path,
        sha256: receipt.sha256,
        trace_id,
    })
}

/// Receive a single advertised file stream into the host's inbox.
pub async fn receive_into_inbox(
    channel: &mut impl TransferChannel,
    open: Envelope,
    folder: &Path,
) -> io::Result<Receipt> {
    let folder_space = async {
        tokio::fs::create_dir_all(folder).await?;
        let folder_meta = tokio::fs::symlink_metadata(folder).await?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if folder_meta.file_attributes() & 0x400 != 0 {
                return Err(invalid("The receive folder is a reparse point."));
            }
        }
        if !folder_meta.is_dir() {
            return Err(invalid("The receive folder is not a directory."));
        }
        fs2::available_space(folder)
    }
    .await;
    match folder_space {
        Ok(bytes) => receive_file(channel, open, folder, bytes).await,
        Err(error) => {
            if let Some(id) = open.payload["streamId"].as_str() {
                send(channel, "stream_accept", &json!({
                    "streamId": id, "accepted": false, "metadata": {}, "error": error.to_string()
                })).await?;
            }
            Err(error)
        }
    }
}

pub fn inbox_stream(open: &Envelope) -> bool {
    open.kind == "stream_open"
        && matches!(
            open.payload["topic"].as_str(),
            Some(FILE_TRANSFER | artifact::TOPIC)
        )
}

pub async fn receive_inbox_stream(
    channel: &mut impl TransferChannel,
    open: Envelope,
    folder: &Path,
) -> io::Result<()> {
    if open.payload["topic"] == artifact::TOPIC {
        return artifact::Store::for_inbox(folder)
            .serve(channel, open)
            .await;
    }
    receive_into_inbox(channel, open, folder).await.map(|_| ())
}

async fn send_content(
    channel: &mut impl TransferChannel,
    id: &str,
    file: &mut File,
    size: u64,
) -> io::Result<Receipt> {
    let acceptance: Accepted = decode(expect_frame(channel, id, "stream_accept").await?)?;
    if !acceptance.accepted {
        return Err(peer_error(acceptance.error));
    }
    let mut sent = 0;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    let mut sequence = 0;
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        sent += count as u64;
        if sent > size {
            return Err(invalid("Source file grew during transfer."));
        }
        hash.update(&buffer[..count]);
        send(
            channel,
            "stream_chunk",
            &Chunk {
                stream_id: id.into(),
                sequence,
                data_base64: STANDARD.encode(&buffer[..count]),
            },
        )
        .await?;
        sequence += 1;
    }
    if sent != size {
        return Err(invalid("Source file size changed during transfer."));
    }
    let checksum = format!("{:x}", hash.finalize());
    send(channel, "stream_close", &json!({"streamId":id,"success":true,"metadata":{"bytesSent":sent,"sha256":checksum},"error":null})).await?;
    let close: Close = decode(expect_frame(channel, id, "stream_close").await?)?;
    if !close.success {
        return Err(peer_error(close.error));
    }
    let receipt: Receipt = serde_json::from_value(close.metadata)?;
    if receipt.bytes_received != sent || !receipt.sha256.eq_ignore_ascii_case(&checksum) {
        return Err(invalid("Peer receipt failed size or SHA-256 verification."));
    }
    Ok(receipt)
}

pub async fn receive_file(
    channel: &mut impl TransferChannel,
    open: Envelope,
    folder: &Path,
    maximum_bytes: u64,
) -> io::Result<Receipt> {
    if open.kind != "stream_open" {
        return Err(invalid("Expected stream_open."));
    }
    let open: Open = decode(open)?;
    if open.metadata.transfer_id.is_some() {
        return receive_segmented(channel, open, folder, maximum_bytes).await;
    }
    let id = &open.stream_id;
    let offer = &open.metadata;
    let reject = if open.topic != TOPIC
        || !safe_name(&offer.file_name)
        || offer.file_size > maximum_bytes
        || offer.transfer_id.is_some()
        || offer
            .destination_path
            .as_ref()
            .is_some_and(|path| !path.is_empty())
    {
        Some(invalid("Unsupported file offer or destination."))
    } else {
        None
    };
    let staged = match reject {
        Some(error) => Err(error),
        None => tempfile::NamedTempFile::new_in(folder),
    };
    let staged = match staged {
        Ok(file) => file,
        Err(error) => {
            send(
                channel,
                "stream_accept",
                &json!({"streamId":id,"accepted":false,"metadata":{},"error":error.to_string()}),
            )
            .await?;
            return Err(error);
        }
    };
    let result = receive_content(channel, id, offer, staged, folder).await;
    if let Err(error) = &result {
        failure(channel, id, error).await;
    }
    result
}

/// Send one transfer as independent protocol streams on a multiplexed connection.
pub async fn send_segmented_file(
    channel: &mut (impl TransferChannel + Send),
    caller: &str,
    target: &str,
    path: &Path,
) -> io::Result<Receipt> {
    let sent = send_segmented_file_to(channel, caller, target, path, None).await?;
    Ok(Receipt {
        saved_path: sent.saved_path,
        bytes_received: sent.bytes_transferred,
        sha256: sent.sha256,
    })
}

pub async fn send_segmented_file_to(
    channel: &mut (impl TransferChannel + Send),
    caller: &str,
    target: &str,
    path: &Path,
    destination: Option<&str>,
) -> io::Result<SentFile> {
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(invalid("Source is not a regular file."));
    }
    let mut file = File::open(path).await?;
    let metadata = file.metadata().await?;
    if metadata.len() < MIN_SEGMENTED {
        drop(file);
        return send_file_to(channel, caller, target, path, destination).await;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| safe_name(name))
        .ok_or_else(|| invalid("Invalid file name."))?;
    if !metadata.is_file() {
        return Err(invalid("Source is not a regular file."));
    }
    let size = metadata.len();
    let stride = size.div_ceil(SEGMENTS).div_ceil(CHUNK as u64) * CHUNK as u64;
    let count = size.div_ceil(stride) as usize;
    let transfer = Uuid::new_v4().simple().to_string();
    let trace = Uuid::new_v4().simple().to_string();
    let mut streams = std::collections::BTreeMap::new();
    let result = async {
        for index in 0..count {
            let id = Uuid::new_v4().simple().to_string();
            let offset = index as u64 * stride;
            let length = (size - offset).min(stride);
            send(
                channel,
                "stream_open",
                &Open {
                    stream_id: id.clone(),
                    caller_node: caller.into(),
                    target_node: target.into(),
                    topic: TOPIC.into(),
                    metadata: Offer {
                        file_name: name.into(),
                        file_size: size,
                        destination_path: destination.map(str::to_owned),
                        transfer_id: Some(transfer.clone()),
                        segment: Segment {
                            segment_index: index,
                            segment_count: count,
                            segment_offset: offset,
                            segment_length: length,
                        },
                    },
                    trace_id: trace.clone(),
                    hop_count: 1,
                },
            )
            .await?;
            streams.insert(id, (offset, length, false, None::<String>));
        }
        for _ in 0..count {
            let frame = transfer_frame(channel).await?;
            let id = frame.payload["streamId"]
                .as_str()
                .ok_or_else(|| invalid("Missing stream ID."))?;
            let stream = streams
                .get_mut(id)
                .ok_or_else(|| invalid("Unknown segmented stream."))?;
            if frame.kind != "stream_accept" || stream.2 {
                return Err(invalid("Expected segment acceptance."));
            }
            let acceptance: Accepted = decode(frame)?;
            if !acceptance.accepted {
                return Err(peer_error(acceptance.error));
            }
            stream.2 = true;
        }
        let readers = futures_util::future::try_join_all(streams.iter().map(
            |(id, (offset, length, _, _))| SegmentSource::open(path, id.clone(), *offset, *length),
        ))
        .await?;
        let (hashes, whole) = tokio::try_join!(
            send_segments(channel, readers),
            hash_source(&mut file, size)
        )?;
        for (id, hash) in hashes {
            streams
                .get_mut(&id)
                .expect("segment source belongs to this transfer")
                .3 = Some(hash);
        }
        let mut final_receipt = None;
        for _ in 0..count {
            let frame = transfer_frame(channel).await?;
            let id = frame.payload["streamId"]
                .as_str()
                .ok_or_else(|| invalid("Missing stream ID."))?;
            if frame.kind != "stream_close" {
                return Err(invalid("Expected segment receipt."));
            }
            let (_, length, _, expected) = streams
                .get_mut(id)
                .ok_or_else(|| invalid("Unknown segmented stream."))?;
            let expected = expected
                .take()
                .ok_or_else(|| invalid("Duplicate segment receipt."))?;
            let close: Close = decode(frame)?;
            if !close.success {
                return Err(peer_error(close.error));
            }
            let receipt: Receipt = serde_json::from_value(close.metadata)?;
            if receipt.saved_path.as_os_str().is_empty() {
                if receipt.bytes_received != *length
                    || !receipt.sha256.eq_ignore_ascii_case(&expected)
                {
                    return Err(invalid("Segment receipt did not match sent data."));
                }
            } else if final_receipt.is_some()
                || receipt.bytes_received != size
                || !receipt.sha256.eq_ignore_ascii_case(&whole)
            {
                return Err(invalid("Final receipt did not match sent data."));
            } else {
                final_receipt = Some(receipt);
            }
        }
        final_receipt.ok_or_else(|| invalid("Receiver did not return a complete file receipt."))
    }
    .await;
    if let Err(error) = &result {
        for id in streams.keys() {
            failure(channel, id, error).await;
        }
    }
    result.map(|receipt| SentFile {
        target_node: target.into(),
        file_name: name.into(),
        bytes_transferred: receipt.bytes_received,
        saved_path: receipt.saved_path,
        sha256: receipt.sha256,
        trace_id: trace,
    })
}

struct SegmentSource {
    file: File,
    id: String,
    length: u64,
    sent: u64,
    sequence: u64,
    buffer: Vec<u8>,
    hash: Option<Sha256>,
}

impl SegmentSource {
    async fn open(path: &Path, id: String, offset: u64, length: u64) -> io::Result<Self> {
        let mut file = File::open(path).await?;
        file.seek(SeekFrom::Start(offset)).await?;
        Ok(Self {
            file,
            id,
            length,
            sent: 0,
            sequence: 0,
            buffer: vec![0; CHUNK],
            hash: Some(Sha256::new()),
        })
    }

    async fn next(&mut self) -> io::Result<Option<(Envelope, Option<String>)>> {
        if self.sent == self.length {
            let Some(hash) = self.hash.take() else {
                return Ok(None);
            };
            let hash = format!("{:x}", hash.finalize());
            let close = Envelope::new(
                "stream_close",
                &json!({"streamId":self.id,"success":true,
                "metadata":{"bytesSent":self.sent,"sha256":hash},"error":null}),
            )?;
            return Ok(Some((close, Some(hash))));
        }
        let count = ((self.length - self.sent).min(CHUNK as u64)) as usize;
        let bytes = &mut self.buffer[..count];
        self.file.read_exact(bytes).await?;
        self.hash
            .as_mut()
            .expect("segment still open")
            .update(&*bytes);
        let chunk = Envelope::new(
            "stream_chunk",
            &Chunk {
                stream_id: self.id.clone(),
                sequence: self.sequence,
                data_base64: STANDARD.encode(bytes),
            },
        )?;
        self.sent += count as u64;
        self.sequence += 1;
        Ok(Some((chunk, None)))
    }
}

async fn send_segments(
    channel: &mut (impl TransferChannel + Send),
    mut readers: Vec<SegmentSource>,
) -> io::Result<Vec<(String, String)>> {
    let mut hashes = Vec::with_capacity(readers.len());
    loop {
        let ready =
            futures_util::future::try_join_all(readers.iter_mut().map(SegmentSource::next)).await?;
        let mut batch = Vec::with_capacity(ready.len());
        for (reader, ready) in readers.iter().zip(ready) {
            if let Some((frame, hash)) = ready {
                batch.push(frame);
                if let Some(hash) = hash {
                    hashes.push((reader.id.clone(), hash));
                }
            }
        }
        if batch.is_empty() {
            return Ok(hashes);
        }
        tokio::time::timeout(DEADLINE, channel.send_batch(batch)).await??;
    }
}

async fn hash_source(file: &mut File, size: u64) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    let mut length = 0;
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        length += count as u64;
        if length > size {
            return Err(invalid("Source file grew during transfer."));
        }
        hash.update(&buffer[..count]);
    }
    if length != size {
        return Err(invalid("Source file size changed during transfer."));
    }
    Ok(format!("{:x}", hash.finalize()))
}

struct ReceivingSegment {
    layout: Segment,
    received: u64,
    sequence: u64,
    hash: Option<Sha256>,
}

async fn receive_segmented(
    channel: &mut impl TransferChannel,
    first: Open,
    folder: &Path,
    maximum_bytes: u64,
) -> io::Result<Receipt> {
    let offer = &first.metadata;
    let count = offer.segment.segment_count;
    if !valid_offer(&first, maximum_bytes) || !(1..=16).contains(&count) {
        let error = invalid("Invalid segmented file offer.");
        send(channel, "stream_accept", &json!({"streamId":first.stream_id,"accepted":false,"metadata":{},"error":error.to_string()})).await?;
        return Err(error);
    }
    let staging = async {
        let staged = tempfile::NamedTempFile::new_in(folder)?;
        let file = File::from_std(staged.reopen()?);
        file.set_len(offer.file_size).await?;
        Ok::<_, io::Error>((staged, file))
    }
    .await;
    let (staged, mut file) = match staging {
        Ok(staging) => staging,
        Err(error) => {
            send(
                channel,
                "stream_accept",
                &json!({"streamId":first.stream_id,
                "accepted":false,"metadata":{},"error":error.to_string()}),
            )
            .await?;
            return Err(error);
        }
    };
    let mut streams = std::collections::BTreeMap::<String, ReceivingSegment>::new();
    let result = async {
        accept_segment(channel, &mut streams, &first, &first, maximum_bytes).await?;
        let mut complete = 0;
        let finish = loop {
            let frame = transfer_frame(channel).await?;
            if frame.kind == "stream_open" {
                accept_segment(channel, &mut streams, &first, &decode(frame)?, maximum_bytes).await?;
                continue;
            }
            let id = frame.payload["streamId"].as_str().ok_or_else(|| invalid("Missing stream ID."))?.to_owned();
            let segment = streams.get_mut(&id).ok_or_else(|| invalid("Unknown segmented stream."))?;
            if frame.kind == "stream_chunk" {
                let chunk: Chunk = decode(frame)?;
                let bytes = segment.receive(chunk)?;
                let start = segment.layout.segment_offset + segment.received - bytes.len() as u64;
                file.seek(SeekFrom::Start(start)).await?;
                file.write_all(&bytes).await?;
            } else if frame.kind == "stream_close" {
                let close: Close = decode(frame)?;
                if !close.success { return Err(peer_error(close.error)); }
                let sent: Sent = serde_json::from_value(close.metadata)?;
                let hash = segment.hash.take().ok_or_else(|| invalid("Duplicate segment close."))?;
                let hash = format!("{:x}", hash.finalize());
                if segment.received != segment.layout.segment_length || sent.bytes_sent != segment.received
                    || !hash.eq_ignore_ascii_case(&sent.sha256) {
                    return Err(invalid("File segment failed size or SHA-256 verification."));
                }
                complete += 1;
                if complete == count { break id; }
                send(channel, "stream_close", &json!({"streamId":id,"success":true,
                    "metadata":{"savedPath":"","bytesReceived":segment.received,"sha256":hash},"error":null})).await?;
            } else {
                return Err(invalid("Unexpected segmented file message."));
            }
        };
        let covered: u64 = streams.values().map(|segment| segment.layout.segment_length).sum();
        if covered != offer.file_size { return Err(invalid("File segments do not cover the declared size.")); }
        file.sync_all().await?;
        file.seek(SeekFrom::Start(0)).await?;
        let mut buffer = vec![0; CHUNK];
        let mut digest = Sha256::new();
        loop {
            let bytes = file.read(&mut buffer).await?;
            if bytes == 0 { break; }
            digest.update(&buffer[..bytes]);
        }
        drop(file);
        let saved_path = save(staged, folder, &offer.file_name)?;
        let receipt = Receipt { saved_path, bytes_received: covered, sha256: format!("{:x}", digest.finalize()) };
        send(channel, "stream_close", &json!({"streamId":finish,"success":true,"metadata":receipt,"error":null})).await?;
        Ok::<_, io::Error>(receipt)
    }.await;
    if let Err(error) = &result {
        for id in streams.keys() {
            failure(channel, id, error).await;
        }
    }
    result
}

fn valid_offer(open: &Open, maximum_bytes: u64) -> bool {
    let offer = &open.metadata;
    open.topic == TOPIC
        && safe_name(&offer.file_name)
        && offer.file_size <= maximum_bytes
        && offer.destination_path.as_deref().is_none_or(str::is_empty)
        && offer.transfer_id.as_ref().is_some_and(|id| !id.is_empty())
}

async fn accept_segment(
    channel: &mut impl TransferChannel,
    streams: &mut std::collections::BTreeMap<String, ReceivingSegment>,
    first: &Open,
    open: &Open,
    maximum_bytes: u64,
) -> io::Result<()> {
    let offer = &open.metadata;
    let layout = offer.segment;
    let end = layout.segment_offset.checked_add(layout.segment_length);
    let accepted = valid_offer(open, maximum_bytes)
        && open.caller_node == first.caller_node
        && open.target_node == first.target_node
        && offer.transfer_id == first.metadata.transfer_id
        && offer.file_name == first.metadata.file_name
        && offer.file_size == first.metadata.file_size
        && layout.segment_count == first.metadata.segment.segment_count
        && layout.segment_index < layout.segment_count
        && layout.segment_length > 0
        && end.is_some_and(|end| end <= offer.file_size)
        && !streams.contains_key(&open.stream_id)
        && streams.values().all(|part| {
            let other = part.layout;
            other.segment_index != layout.segment_index
                && (other.segment_offset + other.segment_length <= layout.segment_offset
                    || end.is_some_and(|end| end <= other.segment_offset))
        });
    let error = (!accepted).then_some("Invalid or overlapping file segment.");
    send(
        channel,
        "stream_accept",
        &json!({"streamId":open.stream_id,"accepted":accepted,"metadata":{},"error":error}),
    )
    .await?;
    if let Some(error) = error {
        return Err(invalid(error));
    }
    streams.insert(
        open.stream_id.clone(),
        ReceivingSegment {
            layout,
            received: 0,
            sequence: 0,
            hash: Some(Sha256::new()),
        },
    );
    Ok(())
}

impl ReceivingSegment {
    fn receive(&mut self, chunk: Chunk) -> io::Result<Vec<u8>> {
        if chunk.sequence != self.sequence || chunk.data_base64.len() > CHUNK.div_ceil(3) * 4 {
            return Err(invalid("Invalid file segment chunk."));
        }
        let hash = self
            .hash
            .as_mut()
            .ok_or_else(|| invalid("Chunk followed segment close."))?;
        let bytes = STANDARD
            .decode(chunk.data_base64)
            .map_err(io::Error::other)?;
        if bytes.is_empty()
            || bytes.len() > CHUNK
            || bytes.len() as u64 > self.layout.segment_length - self.received
        {
            return Err(invalid("Incoming file exceeded segment size."));
        }
        self.received += bytes.len() as u64;
        self.sequence += 1;
        hash.update(&bytes);
        Ok(bytes)
    }
}

async fn transfer_frame(channel: &mut impl TransferChannel) -> io::Result<Envelope> {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let envelope = channel.receive().await?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "Mesh disconnected.")
            })?;
            if envelope.kind != "peers_updated" {
                return Ok(envelope);
            }
        }
    })
    .await?
}

async fn receive_content(
    channel: &mut impl TransferChannel,
    id: &str,
    offer: &Offer,
    staged: tempfile::NamedTempFile,
    folder: &Path,
) -> io::Result<Receipt> {
    let mut file = File::from_std(staged.reopen()?);
    send(
        channel,
        "stream_accept",
        &json!({"streamId":id,"accepted":true,"metadata":{},"error":null}),
    )
    .await?;
    let mut hash = Sha256::new();
    let mut received = 0;
    let mut sequence = 0;
    let sent = loop {
        let envelope = next_frame(channel, id).await?;
        if envelope.kind == "stream_close" {
            let close: Close = decode(envelope)?;
            if !close.success {
                return Err(peer_error(close.error));
            }
            break serde_json::from_value::<Sent>(close.metadata)?;
        }
        if envelope.kind != "stream_chunk" {
            return Err(invalid("Expected file chunk."));
        }
        let chunk: Chunk = decode(envelope)?;
        if chunk.sequence != sequence || chunk.data_base64.len() > CHUNK.div_ceil(3) * 4 {
            return Err(invalid("Invalid file chunk sequence or size."));
        }
        let bytes = STANDARD
            .decode(&chunk.data_base64)
            .map_err(io::Error::other)?;
        if bytes.is_empty()
            || bytes.len() > CHUNK
            || bytes.len() as u64 > offer.file_size - received
        {
            return Err(invalid("Incoming file exceeded declared size."));
        }
        received += bytes.len() as u64;
        sequence += 1;
        hash.update(&bytes);
        file.write_all(&bytes).await?;
    };
    let checksum = format!("{:x}", hash.finalize());
    if received != offer.file_size
        || received != sent.bytes_sent
        || !checksum.eq_ignore_ascii_case(&sent.sha256)
    {
        return Err(invalid(
            "Incoming file failed size or SHA-256 integrity verification.",
        ));
    }
    file.sync_all().await?;
    drop(file);
    let saved_path = save(staged, folder, &offer.file_name)?;
    let receipt = Receipt {
        saved_path,
        sha256: checksum,
        bytes_received: received,
    };
    send(
        channel,
        "stream_close",
        &json!({"streamId":id,"success":true,"metadata":receipt,"error":null}),
    )
    .await?;
    Ok(receipt)
}

fn save(mut staged: tempfile::NamedTempFile, folder: &Path, name: &str) -> io::Result<PathBuf> {
    for suffix in 0..1000 {
        let path = if suffix == 0 {
            folder.join(name)
        } else {
            folder.join(format!("{suffix}-{name}"))
        };
        match staged.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => staged = error.file,
            Err(error) => return Err(error.error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No unique file name available.",
    ))
}

pub(crate) fn safe_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device_suffix = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !name.is_empty()
        && name.len() <= 240
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !device_suffix.is_some_and(|suffix| {
            suffix.chars().count() == 1
                && suffix.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
        })
}

async fn expect_frame(
    channel: &mut impl TransferChannel,
    id: &str,
    kind: &str,
) -> io::Result<Envelope> {
    let frame = next_frame(channel, id).await?;
    if frame.kind == kind {
        return Ok(frame);
    }
    if frame.kind == "stream_close" {
        return Err(peer_error(decode::<Close>(frame)?.error));
    }
    Err(invalid("Unexpected file stream message."))
}

async fn next_frame(channel: &mut impl TransferChannel, id: &str) -> io::Result<Envelope> {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let envelope = channel.receive().await?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "Mesh disconnected.")
            })?;
            if envelope.kind == "peers_updated" {
                continue;
            }
            if envelope.payload["streamId"] == id {
                return Ok(envelope);
            }
            return Err(invalid("Unexpected message on file transfer connection."));
        }
    })
    .await?
}

async fn send(
    channel: &mut impl TransferChannel,
    kind: &str,
    payload: &impl Serialize,
) -> io::Result<()> {
    tokio::time::timeout(DEADLINE, channel.send(Envelope::new(kind, payload)?)).await?
}

async fn failure(channel: &mut impl TransferChannel, id: &str, error: &io::Error) {
    let message = json!({"streamId":id,"success":false,"metadata":{},"error":error.to_string()});
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        send(channel, "stream_close", &message),
    )
    .await;
}

fn decode<T: DeserializeOwned>(envelope: Envelope) -> io::Result<T> {
    envelope.decode().map_err(Into::into)
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn peer_error(error: Option<String>) -> io::Error {
    io::Error::other(error.unwrap_or_else(|| "Peer rejected file transfer.".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fixture {
        incoming: VecDeque<Envelope>,
        outgoing: Vec<Envelope>,
    }

    impl TransferChannel for Fixture {
        async fn send(&mut self, envelope: Envelope) -> io::Result<()> {
            self.outgoing.push(envelope);
            Ok(())
        }

        async fn receive(&mut self) -> io::Result<Option<Envelope>> {
            Ok(self.incoming.pop_front())
        }
    }

    #[tokio::test]
    async fn invalid_checksum_does_not_publish_or_leave_a_partial_file() {
        let folder = tempfile::tempdir().unwrap();
        let existing = folder.path().join("data.bin");
        std::fs::write(&existing, b"existing").unwrap();
        let mut fixture = Fixture {
            incoming: VecDeque::from([
                Envelope::new("stream_chunk", &json!({"streamId":"s","sequence":0,"dataBase64":"AQID"})).unwrap(),
                Envelope::new("stream_close", &json!({"streamId":"s","success":true,"metadata":{"bytesSent":3,"sha256":"invalid"}})).unwrap(),
            ]),
            ..Fixture::default()
        };
        let open = Envelope::new("stream_open", &json!({
            "streamId":"s","callerNode":"a","targetNode":"b","topic":"file.transfer","traceId":"t","hopCount":1,
            "metadata":{"fileName":"data.bin","fileSize":3}
        })).unwrap();
        let error = receive_file(&mut fixture, open, folder.path(), 3)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fixture.outgoing[0].payload["accepted"], true);
        assert_eq!(fixture.outgoing[1].payload["success"], false);
        assert_eq!(std::fs::read(existing).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn overlapping_segments_reject_the_offer_and_remove_staging() {
        let folder = tempfile::tempdir().unwrap();
        let open = |id: &str, index: usize, offset: u64| {
            Envelope::new("stream_open", &json!({
            "streamId":id,"callerNode":"a","targetNode":"b","topic":"file.transfer","traceId":"t","hopCount":1,
            "metadata":{"fileName":"data.bin","fileSize":6,"transferId":"t",
                "segmentIndex":index,"segmentCount":2,"segmentOffset":offset,"segmentLength":3}
        })).unwrap()
        };
        let mut fixture = Fixture {
            incoming: VecDeque::from([open("second", 1, 2)]),
            ..Fixture::default()
        };
        let error = receive_file(&mut fixture, open("first", 0, 0), folder.path(), 6)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Invalid or overlapping file segment.");
        assert_eq!(fixture.outgoing[0].payload["accepted"], true);
        assert_eq!(fixture.outgoing[1].payload["accepted"], false);
        assert_eq!(fixture.outgoing[2].payload["success"], false);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }
}
