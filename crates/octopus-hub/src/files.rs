use crate::Hub;
use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use octopus_mesh::hub_file::{FileInfo, FileList, valid_id, valid_name};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Store {
    root: PathBuf,
    readers: Arc<Mutex<HashMap<String, usize>>>,
}

impl Store {
    pub(super) fn new(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            readers: Arc::default(),
        })
    }

    fn info(&self, id: &str) -> Option<FileInfo> {
        if !valid_id(id) {
            return None;
        }
        let folder = self.root.join(id);
        let file: FileInfo =
            serde_json::from_reader(fs::File::open(folder.join("meta.json")).ok()?).ok()?;
        (file.id == id && folder.join("data").metadata().ok()?.len() == file.size_bytes)
            .then_some(file)
    }
}

struct Download {
    store: Store,
    id: String,
}

impl Drop for Download {
    fn drop(&mut self) {
        let mut readers = self.store.readers.lock().unwrap();
        if let Some(count) = readers.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                readers.remove(&self.id);
            }
        }
    }
}

type Failure = (StatusCode, Json<serde_json::Value>);
type Result<T> = std::result::Result<T, Failure>;

fn failure(status: StatusCode, message: &str) -> Failure {
    (status, Json(json!({"error": message})))
}

fn storage(_: io::Error) -> Failure {
    failure(
        StatusCode::INSUFFICIENT_STORAGE,
        "The Hub could not write the file.",
    )
}

fn missing() -> Failure {
    failure(StatusCode::NOT_FOUND, "File not found.")
}

fn authorized(hub: &Hub, headers: &HeaderMap) -> Result<Store> {
    let store = hub
        .files
        .clone()
        .ok_or_else(|| failure(StatusCode::NOT_FOUND, "The Hub file store is disabled."))?;
    if !hub.authorized(headers) {
        return Err(failure(StatusCode::UNAUTHORIZED, "Invalid Hub credential."));
    }
    Ok(store)
}

pub(super) async fn list(State(hub): State<Hub>, headers: HeaderMap) -> Result<Json<FileList>> {
    let store = authorized(&hub, &headers)?;
    let files = tokio::task::spawn_blocking(move || {
        let mut files: Vec<FileInfo> = fs::read_dir(&store.root)?
            .filter_map(|entry| store.info(entry.ok()?.file_name().to_str()?))
            .collect();
        files.sort_by_cached_key(|file| {
            std::cmp::Reverse(file.uploaded_utc.parse::<jiff::Timestamp>().ok())
        });
        Ok::<_, io::Error>(files)
    })
    .await
    .map_err(|error| storage(io::Error::other(error)))?
    .map_err(storage)?;
    Ok(Json(FileList {
        count: files.len(),
        files,
    }))
}

#[derive(Deserialize)]
pub(super) struct Upload {
    name: String,
    node: Option<String>,
}

pub(super) async fn upload(
    State(hub): State<Hub>,
    Query(args): Query<Upload>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let store = authorized(&hub, &headers)?;
    if !valid_name(&args.name) {
        return Err(failure(StatusCode::BAD_REQUEST, "Invalid file name."));
    }
    let length: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .ok_or_else(|| failure(StatusCode::LENGTH_REQUIRED, "Content-Length is required."))?;
    if fs2::available_space(&store.root).map_err(storage)? < length {
        return Err(failure(
            StatusCode::INSUFFICIENT_STORAGE,
            "The Hub disk is full.",
        ));
    }
    let staging = tempfile::Builder::new()
        .prefix(".upload-")
        .tempdir_in(&store.root)
        .map_err(storage)?;
    let mut file = tokio::fs::File::create(staging.path().join("data"))
        .await
        .map_err(storage)?;
    let mut input = body.into_data_stream();
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = input.next().await {
        let chunk =
            chunk.map_err(|_| failure(StatusCode::BAD_REQUEST, "The upload was interrupted."))?;
        if chunk.len() as u64 > length - size {
            return Err(failure(StatusCode::BAD_REQUEST, "Incorrect upload length."));
        }
        size += chunk.len() as u64;
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(storage)?;
    }
    if size != length {
        return Err(failure(StatusCode::BAD_REQUEST, "Incorrect upload length."));
    }
    file.sync_all().await.map_err(storage)?;
    drop(file);
    let info = FileInfo {
        id: Uuid::new_v4().simple().to_string(),
        file_name: args.name,
        size_bytes: size,
        sha256: format!("{:x}", hash.finalize()),
        uploaded_by: args
            .node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .into(),
        uploaded_utc: jiff::Timestamp::now().to_string(),
    };
    let mut meta = tokio::fs::File::create(staging.path().join("meta.json"))
        .await
        .map_err(storage)?;
    meta.write_all(
        &serde_json::to_vec(&info)
            .map_err(io::Error::other)
            .map_err(storage)?,
    )
    .await
    .map_err(storage)?;
    meta.sync_all().await.map_err(storage)?;
    drop(meta);
    // Keep the directory commit synchronous so cancellation cannot split ownership of the staging path.
    fs::rename(staging.path(), store.root.join(&info.id)).map_err(storage)?;
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, format!("/api/files/{}", info.id))],
        Json(info),
    )
        .into_response())
}

pub(super) async fn download(
    State(hub): State<Hub>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let store = authorized(&hub, &headers)?;
    let id = id.to_ascii_lowercase();
    let (info, lease) = {
        let mut readers = store.readers.lock().unwrap();
        let info = store.info(&id).ok_or_else(missing)?;
        *readers.entry(id.clone()).or_default() += 1;
        (
            info,
            Download {
                store: store.clone(),
                id,
            },
        )
    };
    let total = info.size_bytes;
    let requested = headers.get(header::RANGE);
    let Some((start, len)) = range(requested, total) else {
        return Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{total}"))],
        )
            .into_response());
    };
    let mut file = tokio::fs::File::open(store.root.join(&info.id).join("data"))
        .await
        .map_err(storage)?;
    file.seek(io::SeekFrom::Start(start))
        .await
        .map_err(storage)?;
    let stream = ReaderStream::new(file.take(len)).map(move |chunk| {
        let _ = &lease;
        chunk
    });
    let status = if requested.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len);
    if requested.is_some() {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", start + len - 1),
        );
    }
    Ok(response
        .body(Body::from_stream(stream))
        .expect("valid download headers"))
}

fn range(header: Option<&header::HeaderValue>, size: u64) -> Option<(u64, u64)> {
    let Some(header) = header else {
        return Some((0, size));
    };
    if size == 0 {
        return None;
    }
    let (start, end) = header
        .to_str()
        .ok()?
        .strip_prefix("bytes=")?
        .split_once('-')?;
    if start.is_empty() {
        let length = end.parse::<u64>().ok()?.min(size);
        return (length > 0).then_some((size - length, length));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().ok()?.min(size - 1)
    };
    (end >= start).then(|| (start, end - start + 1))
}

pub(super) async fn delete(
    State(hub): State<Hub>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<FileInfo>> {
    let store = authorized(&hub, &headers)?;
    let id = id.to_ascii_lowercase();
    tokio::task::spawn_blocking(move || {
        let readers = store.readers.lock().unwrap();
        let info = store.info(&id).ok_or_else(missing)?;
        if readers.contains_key(&id) {
            return Err(failure(
                StatusCode::CONFLICT,
                "The file is being downloaded.",
            ));
        }
        let retired = tempfile::tempdir_in(&store.root).map_err(storage)?;
        fs::rename(store.root.join(&id), retired.path().join("deleted")).map_err(storage)?;
        drop(readers);
        retired.close().map_err(storage)?;
        Ok(Json(info))
    })
    .await
    .map_err(|error| storage(io::Error::other(error)))?
}
