use super::{
    CHUNK, Chunk, Close, TransferChannel, decode, expect_frame, failure, invalid, next_frame,
    peer_error, safe_name, send,
};
use crate::protocol::Envelope;
use base64::{Engine, engine::general_purpose::STANDARD};
use jiff::Timestamp;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
use uuid::Uuid;

pub const TOPIC: &str = "artifact.fetch";
const RETENTION: Duration = Duration::from_secs(72 * 3600);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub artifact_id: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub created_utc: Timestamp,
}

#[derive(Clone)]
pub struct Store(PathBuf);

impl Store {
    pub fn for_inbox(inbox: &Path) -> Self {
        Self::new(inbox.with_file_name("mesh-artifacts"))
    }

    pub fn new(folder: PathBuf) -> Self {
        Self(folder)
    }

    pub async fn publish(&self, path: &Path, name: Option<&str>) -> io::Result<Metadata> {
        if !fs::metadata(path).await?.is_file() {
            return Err(invalid("Source is not a regular file."));
        }
        let name = name
            .or_else(|| path.file_name().and_then(|name| name.to_str()))
            .filter(|name| safe_name(name))
            .ok_or_else(|| invalid("Invalid artifact file name."))?;
        fs::create_dir_all(&self.0).await?;
        let stage = tempfile::Builder::new()
            .prefix(".artifact-")
            .tempdir_in(&self.0)?;
        let mut input = fs::File::open(path).await?;
        let mut output = fs::File::create(stage.path().join("data")).await?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; CHUNK];
        let mut size = 0;
        loop {
            let read = input.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read]).await?;
            hash.update(&buffer[..read]);
            size += read as u64;
        }
        output.sync_all().await?;
        drop(output);
        let metadata = Metadata {
            artifact_id: Uuid::new_v4().simple().to_string(),
            file_name: name.into(),
            size_bytes: size,
            sha256: format!("{:x}", hash.finalize()),
            created_utc: Timestamp::now(),
        };
        let mut manifest = fs::File::create(stage.path().join("meta.json")).await?;
        manifest.write_all(&serde_json::to_vec(&metadata)?).await?;
        manifest.sync_all().await?;
        drop(manifest);
        std::fs::rename(stage.path(), self.0.join(&metadata.artifact_id))?;
        self.prune().await;
        Ok(metadata)
    }

    async fn prune(&self) {
        let Ok(mut entries) = fs::read_dir(&self.0).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|id| Uuid::parse_str(id).is_ok()) else {
                continue;
            };
            if let Ok(meta) = self.metadata(name).await
                && expired(&meta)
            {
                let _ = fs::remove_file(entry.path().join("meta.json")).await;
                let _ = fs::remove_file(entry.path().join("data")).await;
                let _ = fs::remove_dir(entry.path()).await;
            }
        }
    }

    async fn metadata(&self, id: &str) -> io::Result<Metadata> {
        if !valid_id(id) {
            return Err(invalid("Invalid artifact ID."));
        }
        let bytes = fs::read(self.0.join(id).join("meta.json")).await?;
        let metadata: Metadata = serde_json::from_slice(&bytes)?;
        if metadata.artifact_id != id {
            return Err(invalid("Artifact manifest does not match its ID."));
        }
        Ok(metadata)
    }

    pub async fn serve(
        &self,
        channel: &mut impl TransferChannel,
        open: Envelope,
    ) -> io::Result<()> {
        let id = open.payload["streamId"]
            .as_str()
            .filter(|id| Uuid::parse_str(id).is_ok())
            .ok_or_else(|| invalid("Invalid stream ID."))?;
        let file = async {
            let artifact = open.payload["metadata"]["artifactId"]
                .as_str()
                .ok_or_else(|| invalid("Missing artifact ID."))?;
            let metadata = self.metadata(artifact).await?;
            if expired(&metadata) {
                return Err(invalid("Artifact expired."));
            }
            let file = fs::File::open(self.0.join(artifact).join("data")).await?;
            if file.metadata().await?.len() != metadata.size_bytes {
                return Err(invalid("Artifact data does not match its manifest."));
            }
            Ok((metadata, file))
        }
        .await;
        let Ok((metadata, mut file)) = file else {
            return send(
                channel,
                "stream_accept",
                &json!({"streamId": id, "accepted": false,
                "metadata": {}, "error": "Artifact not found or expired."}),
            )
            .await;
        };
        let result = async {
            send(
                channel,
                "stream_accept",
                &json!({"streamId": id, "accepted": true, "metadata": metadata}),
            )
            .await?;
            let mut buffer = vec![0; CHUNK];
            let mut sequence = 0;
            let mut remaining = metadata.size_bytes;
            loop {
                let count = file.read(&mut buffer).await?;
                if count == 0 {
                    break;
                }
                if count as u64 > remaining {
                    return Err(invalid("Artifact size changed."));
                }
                remaining -= count as u64;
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
            if remaining != 0 {
                return Err(invalid("Artifact size changed."));
            }
            complete(channel, id).await?;
            let reply: Close = decode(expect_frame(channel, id, "stream_close").await?)?;
            if !reply.success {
                return Err(peer_error(reply.error));
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            failure(channel, id, error).await;
        }
        result
    }
}

fn expired(meta: &Metadata) -> bool {
    meta.created_utc
        .checked_add(RETENTION)
        .is_ok_and(|end| end < Timestamp::now())
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

pub fn format_handle(node: &str, id: &str) -> String {
    format!(
        "artifact://{}/{id}",
        utf8_percent_encode(node, NON_ALPHANUMERIC)
    )
}

pub fn parse_handle(handle: &str) -> io::Result<(String, String)> {
    let parse = || {
        let (scheme, locator) = handle.trim().split_once("://")?;
        if !scheme.eq_ignore_ascii_case("artifact") {
            return None;
        }
        let (node, id) = locator.split_once('/')?;
        let node = percent_decode_str(node).decode_utf8().ok()?.into_owned();
        let id = percent_decode_str(id).decode_utf8().ok()?.into_owned();
        (!node.trim().is_empty() && valid_id(&id)).then_some((node, id))
    };
    parse().ok_or_else(|| invalid("Invalid artifact handle."))
}

pub async fn fetch(
    channel: &mut impl TransferChannel,
    caller: &str,
    target: &str,
    artifact: &str,
    path: &Path,
) -> io::Result<Metadata> {
    let folder = path
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("An absolute destination file path is required."))?;
    fs::create_dir_all(folder).await?;
    let id = Uuid::new_v4().simple().to_string();
    send(channel, "stream_open", &json!({"streamId": id, "callerNode": caller, "targetNode": target,
        "topic": TOPIC, "metadata": {"artifactId": artifact}, "traceId": Uuid::new_v4().simple().to_string(), "hopCount": 1})).await?;
    let result = async {
        let accepted = expect_frame(channel, &id, "stream_accept").await?;
        if accepted.payload["accepted"] != true {
            return Err(peer_error(
                accepted.payload["error"].as_str().map(str::to_owned),
            ));
        }
        let metadata: Metadata = serde_json::from_value(accepted.payload["metadata"].clone())?;
        if metadata.artifact_id != artifact || fs2::available_space(folder)? < metadata.size_bytes {
            return Err(invalid(
                "Invalid artifact metadata or insufficient disk space.",
            ));
        }
        let stage = tempfile::NamedTempFile::new_in(folder)?;
        let mut output = fs::File::from_std(stage.reopen()?);
        let mut hash = Sha256::new();
        let mut size = 0;
        let mut sequence = 0;
        loop {
            let frame = next_frame(channel, &id).await?;
            if frame.kind == "stream_close" {
                let close: Close = decode(frame)?;
                if !close.success {
                    return Err(peer_error(close.error));
                }
                break;
            }
            if frame.kind != "stream_chunk" {
                return Err(invalid("Unexpected artifact frame."));
            }
            let chunk: Chunk = decode(frame)?;
            let bytes = STANDARD
                .decode(chunk.data_base64)
                .map_err(io::Error::other)?;
            if chunk.sequence != sequence || bytes.len() as u64 > metadata.size_bytes - size {
                return Err(invalid("Invalid artifact chunk."));
            }
            output.write_all(&bytes).await?;
            hash.update(&bytes);
            size += bytes.len() as u64;
            sequence += 1;
        }
        if size != metadata.size_bytes
            || !metadata
                .sha256
                .eq_ignore_ascii_case(&format!("{:x}", hash.finalize()))
        {
            return Err(invalid("Artifact integrity check failed."));
        }
        output.sync_all().await?;
        drop(output);
        stage.persist_noclobber(path).map_err(|error| error.error)?;
        complete(channel, &id).await?;
        Ok(metadata)
    }
    .await;
    if let Err(error) = &result {
        failure(channel, &id, error).await;
    }
    result
}

async fn complete(channel: &mut impl TransferChannel, id: &str) -> io::Result<()> {
    send(
        channel,
        "stream_close",
        &json!({"streamId": id, "success": true, "metadata": {}, "error": null}),
    )
    .await
}
