use reqwest::{Client, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use url::Url;

pub const APP_X64: &str = "Octopus.App.win-x64-setup.exe";
pub const APP_ARM64: &str = "Octopus.App.win-arm64-setup.exe";
pub const LEGACY_APP_X64: &str = "WindowsAxon.Rust.win-x64-setup.exe";
pub const LEGACY_APP_ARM64: &str = "WindowsAxon.Rust.win-arm64-setup.exe";
const RELEASES: &str = "https://api.github.com/repos/wooly905/WindowsAxon/releases";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.trim().trim_start_matches(['v', 'V']).split('.');
        let major = parts.next()?.parse::<i32>().ok()?.try_into().ok()?;
        let minor = parts.next()?.parse::<i32>().ok()?.try_into().ok()?;
        let build = parts
            .next()
            .map_or(Some(0), |part| part.parse::<i32>().ok()?.try_into().ok())?;
        if let Some(revision) = parts.next()
            && revision.parse::<u32>().ok()? > i32::MAX as u32
        {
            return None;
        }
        parts.next().is_none().then_some(Self(major, minor, build))
    }
}

#[derive(Debug)]
pub struct ReleaseInfo {
    pub version: Version,
    pub page_url: Url,
    exe_name: String,
    exe_url: Url,
    sha256_url: Url,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<serde_json::Value>,
}

impl ReleaseInfo {
    pub fn parse(json: &str, exe_name: &str) -> Option<Self> {
        if !matches!(
            exe_name,
            APP_X64 | APP_ARM64 | LEGACY_APP_X64 | LEGACY_APP_ARM64
        ) {
            return None;
        }
        let release: GitHubRelease = serde_json::from_str(json).ok()?;
        let version = Version::parse(release.tag_name.strip_prefix("rust-v")?)?;
        let page_url = https_url(&release.html_url)?;
        let mut assets = BTreeMap::new();
        for asset in &release.assets {
            if let (Some(name), Some(url)) = (
                asset["name"].as_str(),
                asset["browser_download_url"].as_str().and_then(https_url),
            ) {
                assets.entry(name.to_ascii_lowercase()).or_insert(url);
            }
        }
        let key = exe_name.to_ascii_lowercase();
        Some(Self {
            version,
            page_url,
            exe_name: exe_name.into(),
            exe_url: assets.remove(&key)?,
            sha256_url: assets.remove(&format!("{key}.sha256"))?,
        })
    }

    pub fn should_prompt(&self, current: Version, skipped: Option<&str>) -> bool {
        self.version > current
            && skipped
                .and_then(Version::parse)
                .is_none_or(|version| self.version > version)
    }
}

fn https_url(raw: &str) -> Option<Url> {
    let url = crate::settings::http_endpoint(raw)?;
    (url.scheme() == "https").then_some(url)
}

fn app_assets() -> [&'static str; 2] {
    if cfg!(target_arch = "aarch64") {
        [APP_ARM64, LEGACY_APP_ARM64]
    } else {
        [APP_X64, LEGACY_APP_X64]
    }
}

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("The checksum file does not contain a SHA-256 hash.")]
    InvalidChecksum,
    #[error("The downloaded file does not match its SHA-256 checksum.")]
    HashMismatch,
}

pub struct Updater {
    http: Client,
}

impl Updater {
    pub fn new() -> Result<Self, UpdateError> {
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::limited(5))
            .user_agent("Octopus")
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self { http })
    }

    pub async fn latest_app(&self) -> Option<ReleaseInfo> {
        let response = self
            .http
            .get(RELEASES)
            .query(&[("per_page", "30")])
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let releases: Vec<serde_json::Value> = response.json().await.ok()?;
        releases
            .into_iter()
            .filter(|release| release["draft"] == false && release["prerelease"] == false)
            .filter_map(|release| {
                let json = release.to_string();
                app_assets()
                    .into_iter()
                    .find_map(|asset| ReleaseInfo::parse(&json, asset))
            })
            .max_by_key(|release| release.version)
    }

    pub async fn download(
        &self,
        release: &ReleaseInfo,
        folder: &Path,
    ) -> Result<PathBuf, UpdateError> {
        let mut checksum = self
            .http
            .get(release.sha256_url.clone())
            .send()
            .await?
            .error_for_status()?;
        let mut line = Vec::new();
        while let Some(chunk) = checksum.chunk().await? {
            if line.len() + chunk.len() > 4096 {
                return Err(UpdateError::InvalidChecksum);
            }
            line.extend_from_slice(&chunk);
        }
        let line = std::str::from_utf8(&line).map_err(|_| UpdateError::InvalidChecksum)?;
        let expected = parse_sha256(line)?;
        tokio::fs::create_dir_all(folder).await?;
        let staged = tempfile::NamedTempFile::new_in(folder)?;
        let mut file = tokio::fs::File::from_std(staged.reopen()?);
        let mut response = self
            .http
            .get(release.exe_url.clone())
            .send()
            .await?
            .error_for_status()?;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            hash.update(&chunk);
            file.write_all(&chunk).await?;
        }
        if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected) {
            return Err(UpdateError::HashMismatch);
        }
        file.sync_all().await?;
        drop(file);
        let target = folder.join(&release.exe_name);
        staged.persist(&target).map_err(|error| error.error)?;
        Ok(target)
    }
}

pub fn parse_sha256(line: &str) -> Result<&str, UpdateError> {
    line.split_whitespace()
        .next()
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(UpdateError::InvalidChecksum)
}
