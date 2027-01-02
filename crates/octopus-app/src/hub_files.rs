use crate::mesh::Snapshot;
use futures_util::StreamExt;
use octopus_core::{
    agent::{Agent, AgentError},
    approval::{RiskLevel, ToolRisk},
    chat::ToolDefinition,
};
use octopus_mesh::hub_file::{FileInfo, FileList, valid_id, valid_name};
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::watch,
};
use tokio_util::io::ReaderStream;
use url::Url;

#[derive(Clone)]
pub(crate) struct Client {
    http: reqwest::Client,
    endpoint: Url,
    token: Option<Arc<str>>,
    node: String,
}

impl Client {
    pub(crate) fn new(url: &Url, token: Option<&str>, node: &str) -> Result<Self, String> {
        let port = url.port_or_known_default();
        let mut endpoint = url.clone();
        endpoint
            .set_scheme(if url.scheme() == "wss" {
                "https"
            } else {
                "http"
            })
            .map_err(|_| "Invalid Hub endpoint.")?;
        endpoint.set_port(port).map_err(|_| "Invalid Hub port.")?;
        endpoint.set_path("/api/files");
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(45))
                .build()
                .map_err(error)?,
            endpoint,
            token: token.map(|token| Arc::from(token.trim())),
            node: node.into(),
        })
    }

    fn request(&self, method: Method, id: Option<&str>) -> RequestBuilder {
        let mut url = self.endpoint.clone();
        if let Some(id) = id {
            url.path_segments_mut()
                .expect("Hub endpoint is HTTP")
                .push(id);
        }
        let request = self.http.request(method, url);
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn list(&self) -> Result<FileList, String> {
        ok(self.request(Method::GET, None).send().await)
            .await?
            .json()
            .await
            .map_err(error)
    }

    async fn upload(&self, source: &Path) -> Result<FileInfo, String> {
        let source = std::path::absolute(source).map_err(error)?;
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_name(name))
            .ok_or("Invalid file name.")?;
        if !tokio::fs::metadata(&source).await.map_err(error)?.is_file() {
            return Err("sourcePath must identify a regular file.".into());
        }
        let file = tokio::fs::File::open(&source).await.map_err(error)?;
        let length = file.metadata().await.map_err(error)?.len();
        let hash = Arc::new(Mutex::new(Sha256::new()));
        let stream_hash = hash.clone();
        let stream = ReaderStream::new(file.take(length)).map(move |chunk| {
            if let Ok(bytes) = &chunk {
                stream_hash.lock().unwrap().update(bytes);
            }
            chunk
        });
        let info: FileInfo = ok(self
            .request(Method::PUT, None)
            .query(&[("name", name), ("node", &self.node)])
            .header(header::CONTENT_LENGTH, length)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await)
        .await?
        .json()
        .await
        .map_err(error)?;
        let sent = format!("{:x}", hash.lock().unwrap().clone().finalize());
        if info.size_bytes != length || !info.sha256.eq_ignore_ascii_case(&sent) {
            return Err("Hub upload integrity check failed.".into());
        }
        Ok(info)
    }

    async fn download(&self, id: &str, folder: &Path, cache: &Path) -> Result<Value, String> {
        if !folder.is_absolute() {
            return Err("destinationFolder must be absolute.".into());
        }
        let info = self
            .list()
            .await?
            .files
            .into_iter()
            .find(|file| file.id == id)
            .ok_or("File not found.")?;
        if !valid_name(&info.file_name) {
            return Err("Hub returned an unsafe file name.".into());
        }
        tokio::fs::create_dir_all(folder).await.map_err(error)?;
        tokio::fs::create_dir_all(cache).await.map_err(error)?;
        let identity = format!("{}\n{}\n{}", self.endpoint, id, folder.display());
        let partial = cache.join(format!("{:x}.part", Sha256::digest(identity.as_bytes())));
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&partial)
            .await
            .map_err(error)?
            .into_std()
            .await;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|_| "This download is already running.")?;
        let mut file = tokio::fs::File::from_std(file);
        let mut offset = file.metadata().await.map_err(error)?.len();
        if offset > info.size_bytes {
            file.set_len(0).await.map_err(error)?;
            offset = 0;
        }
        if offset < info.size_bytes || offset == 0 {
            let mut request = self.request(Method::GET, Some(id));
            if offset > 0 {
                request = request.header(header::RANGE, format!("bytes={offset}-"));
            }
            let mut response = ok(request.send().await).await?;
            if response.status() == StatusCode::OK {
                offset = 0;
                file.set_len(0).await.map_err(error)?;
            } else {
                let expected =
                    format!("bytes {offset}-{}/{}", info.size_bytes - 1, info.size_bytes);
                if response.status() != StatusCode::PARTIAL_CONTENT
                    || offset == 0
                    || response
                        .headers()
                        .get(header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        != Some(&expected)
                {
                    return Err("Hub returned an unexpected download range.".into());
                }
            }
            file.seek(io::SeekFrom::Start(offset))
                .await
                .map_err(error)?;
            while let Some(bytes) = response.chunk().await.map_err(error)? {
                if bytes.len() as u64 > info.size_bytes - offset {
                    file.set_len(0).await.map_err(error)?;
                    return Err("Hub download exceeded the advertised size.".into());
                }
                file.write_all(&bytes).await.map_err(error)?;
                offset += bytes.len() as u64;
            }
            file.flush().await.map_err(error)?;
        }
        if offset != info.size_bytes {
            return Err("Hub download ended before the advertised size.".into());
        }
        file.rewind().await.map_err(error)?;
        let output = tempfile::NamedTempFile::new_in(folder).map_err(error)?;
        let mut destination = tokio::fs::File::from_std(output.reopen().map_err(error)?);
        let mut hash = Sha256::new();
        let mut bytes = vec![0; 128 * 1024];
        loop {
            let count = file.read(&mut bytes).await.map_err(error)?;
            if count == 0 {
                break;
            }
            hash.update(&bytes[..count]);
            destination
                .write_all(&bytes[..count])
                .await
                .map_err(error)?;
        }
        if !info
            .sha256
            .eq_ignore_ascii_case(&format!("{:x}", hash.finalize()))
        {
            file.set_len(0).await.map_err(error)?;
            return Err("Hub download integrity check failed.".into());
        }
        destination.sync_all().await.map_err(error)?;
        drop(destination);
        let saved = publish(output, folder, &info.file_name)?;
        let _ = tokio::fs::remove_file(&partial).await;
        Ok(
            json!({"id": info.id, "fileName": info.file_name, "sizeBytes": info.size_bytes,
            "sha256": info.sha256, "savedPath": saved}),
        )
    }
}

fn publish(
    mut temp: tempfile::NamedTempFile,
    folder: &Path,
    name: &str,
) -> Result<PathBuf, String> {
    let (stem, ext) = name
        .rsplit_once('.')
        .map_or((name, String::new()), |(stem, ext)| {
            if stem.is_empty() {
                (name, String::new())
            } else {
                (stem, format!(".{ext}"))
            }
        });
    for index in 0..10000 {
        let saved = folder.join(if index == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({index}){ext}")
        });
        match temp.persist_noclobber(&saved) {
            Ok(_) => return Ok(saved),
            Err(failure) if failure.error.kind() == io::ErrorKind::AlreadyExists => {
                temp = failure.file
            }
            Err(failure) => return Err(error(failure.error)),
        }
    }
    Err("No unused destination file name.".into())
}

fn error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

async fn ok(response: reqwest::Result<Response>) -> Result<Response, String> {
    let response = response.map_err(|error| error.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "Hub file request returned HTTP {}.",
            response.status()
        ));
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    source_path: Option<PathBuf>,
    file_id: Option<String>,
    destination_folder: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum Operation {
    List,
    Upload,
    Download,
    Delete,
}

pub(crate) fn register(
    agent: &mut Agent<'_>,
    mesh: watch::Receiver<Snapshot>,
    profile: PathBuf,
) -> Result<(), AgentError> {
    let string = json!({"type": "string"});
    for (op, name, description, level, outbound, properties, required) in [
        (
            Operation::List,
            "hub_file_list",
            "List stored files on the central Hub.",
            RiskLevel::Read,
            false,
            json!({}),
            json!([]),
        ),
        (
            Operation::Upload,
            "hub_file_upload",
            "Upload a local file to the central Hub.",
            RiskLevel::Change,
            true,
            json!({"sourcePath": string}),
            json!(["sourcePath"]),
        ),
        (
            Operation::Download,
            "hub_file_download",
            "Download a stored Hub file by ID into a local folder.",
            RiskLevel::Change,
            false,
            json!({"fileId": string, "destinationFolder": {"type": ["string", "null"]}}),
            json!(["fileId"]),
        ),
        (
            Operation::Delete,
            "hub_file_delete",
            "Permanently delete a stored file from the central Hub.",
            RiskLevel::Danger,
            false,
            json!({"fileId": string}),
            json!(["fileId"]),
        ),
    ] {
        let mesh = mesh.clone();
        let profile = profile.clone();
        agent.add_tool(
            ToolDefinition { name: name.into(), description: description.into(),
                parameters: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}) },
            ToolRisk { level, outbound, policy_driven: false },
            Box::new(move |call| {
                let store = mesh.borrow().hub_store.clone();
                let profile = profile.clone();
                Box::pin(async move {
                    let store = store.ok_or("The Hub file store needs a connected central Hub.")?;
                    let args: Args = serde_json::from_value(Value::Object(call.arguments.clone())).map_err(error)?;
                    let id = |id: Option<String>| id.map(|id| id.trim().to_ascii_lowercase())
                        .filter(|id| valid_id(id)).ok_or("Enter a valid fileId.");
                    let result = match op {
                        Operation::List => json!(store.list().await?),
                        Operation::Upload => json!(store.upload(&args.source_path.ok_or("sourcePath is required.")?).await?),
                        Operation::Download => {
                            let folder = args.destination_folder.unwrap_or_else(||
                                std::env::var_os("USERPROFILE").map(PathBuf::from)
                                    .map(|home| home.join("Downloads").join("WindowsAxon"))
                                    .unwrap_or_else(|| profile.join("received")));
                            store.download(&id(args.file_id)?, &folder, &profile.join("hub-downloads")).await?
                        }
                        Operation::Delete => {
                            let reply: FileInfo = ok(store.request(Method::DELETE, Some(&id(args.file_id)?)).send().await)
                                .await?.json().await.map_err(error)?;
                            json!({"deleted": true, "file": reply})
                        }
                    };
                    Ok(result.to_string())
                })
            }),
        )?;
    }
    Ok(())
}
