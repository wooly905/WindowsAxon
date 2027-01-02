use octopus_core::{
    settings::{Settings, may_send_secret},
    windows_credentials::WindowsCredentialStore,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env, fs,
    io::{self, Write},
    path::PathBuf,
};
use url::Url;
use uuid::Uuid;

#[derive(Clone)]
pub struct Profile {
    pub folder: PathBuf,
    pub settings: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialChanges {
    api_key: Option<String>,
    hub_token: Option<String>,
    pair_key: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CredentialStatus {
    api_keys: Vec<String>,
    hub_token: bool,
    pair_key: bool,
}

impl CredentialStatus {
    pub(crate) fn redact(settings: &mut Settings) -> Self {
        let mut api_keys = Vec::new();
        for (name, endpoint) in &mut settings.models.endpoints {
            if endpoint
                .api_key
                .take()
                .is_some_and(|key| !key.trim().is_empty())
            {
                api_keys.push(name.clone());
            }
        }
        let mesh = &mut settings.models.chat.mesh;
        let hub_token = mesh
            .remove("Token")
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        let pair_key = mesh
            .remove("PairKey")
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        Self {
            api_keys,
            hub_token,
            pair_key,
        }
    }
}

pub(crate) fn prepare_credentials(
    updated: &mut Settings,
    previous: &Settings,
    changes: CredentialChanges,
) -> Result<Vec<(String, String)>, String> {
    let mut pending = Vec::new();
    for (name, endpoint) in &mut updated.models.endpoints {
        let saved = previous
            .models
            .endpoints
            .get(name)
            .filter(|saved| same_url(&saved.base_url, &endpoint.base_url));
        let selected = *name == updated.models.chat.endpoint;
        let change = if selected {
            changes.api_key.as_deref()
        } else {
            None
        };
        endpoint.api_key = credential_reference(
            change,
            saved.and_then(|entry| entry.api_key.as_deref()),
            &mut pending,
        )?;
        if selected
            && endpoint.api_key.is_some()
            && !Url::parse(&endpoint.base_url)
                .ok()
                .is_some_and(|url| may_send_secret(&url))
        {
            return Err("Use HTTPS for a remote endpoint with an API key. HTTP is allowed only for loopback addresses.".into());
        }
    }
    let mesh = &mut updated.models.chat.mesh;
    let saved = &previous.models.chat.mesh;
    let same_hub = same_url(
        mesh.get("HubUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        saved
            .get("HubUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let token = saved
        .get("Token")
        .and_then(Value::as_str)
        .filter(|_| same_hub);
    let pair_key = saved.get("PairKey").and_then(Value::as_str);
    for (field, change, saved) in [
        ("Token", changes.hub_token.as_deref(), token),
        ("PairKey", changes.pair_key.as_deref(), pair_key),
    ] {
        if let Some(reference) = credential_reference(change, saved, &mut pending)? {
            mesh.insert(field.into(), Value::String(reference));
        } else {
            mesh.remove(field);
        }
    }
    Ok(pending)
}

fn same_url(left: &str, right: &str) -> bool {
    let (left, right) = (left.trim(), right.trim());
    left == right
        || Url::parse(left)
            .ok()
            .zip(Url::parse(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn credential_reference(
    change: Option<&str>,
    saved: Option<&str>,
    pending: &mut Vec<(String, String)>,
) -> Result<Option<String>, String> {
    if change.is_none()
        && let Some(reference) = saved.filter(|value| value.starts_with("credential:"))
    {
        return Ok(Some(reference.into()));
    }
    let key = change.or(saved).unwrap_or_default().trim();
    if key.is_empty() {
        return Ok(None);
    }
    if key.chars().any(char::is_control) {
        return Err("An API key, Hub token, or pair key contains an invalid character.".into());
    }
    let target = format!("WindowsAxon/rust-desktop/{}", Uuid::new_v4().simple());
    let reference = format!("credential:{target}");
    pending.push((target, key.into()));
    Ok(Some(reference))
}

impl Profile {
    pub fn from_args() -> io::Result<Self> {
        let local = env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA is missing."))?;
        let mut folder = PathBuf::from(local).join("WindowsAxon");
        let mut settings = None;
        let mut args = env::args_os().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--data-dir" || arg == "--config" {
                let value = args
                    .next()
                    .ok_or_else(|| io::Error::other("The option needs a path."))?;
                if arg == "--data-dir" {
                    folder = std::path::absolute(value)?;
                } else {
                    settings = Some(std::path::absolute(value)?);
                }
            }
        }
        let settings = settings.unwrap_or_else(|| folder.join("settings.json"));
        Ok(Self { folder, settings })
    }

    pub fn load(&self) -> Result<Settings, String> {
        match fs::read_to_string(&self.settings) {
            Ok(json) => Settings::load(&json).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn consensus_folder(&self) -> PathBuf {
        self.settings
            .parent()
            .expect("settings path is absolute")
            .join("consensus")
    }

    pub fn save(&self, settings: &Settings, pending: &[(String, String)]) -> Result<(), String> {
        let json = serde_json::to_string_pretty(settings).map_err(|error| error.to_string())?;
        let store = WindowsCredentialStore;
        let mut written = 0;
        let result = (|| -> Result<(), String> {
            for (name, key) in pending {
                store.write(name, key).map_err(|error| {
                    format!("Could not save the key in Windows Credential Manager: {error}")
                })?;
                written += 1;
            }
            let parent = self.settings.parent().expect("settings path is absolute");
            (|| -> io::Result<()> {
                fs::create_dir_all(parent)?;
                let mut file = tempfile::NamedTempFile::new_in(parent)?;
                writeln!(file, "{json}")?;
                file.as_file().sync_all()?;
                file.persist(&self.settings)?;
                Ok(())
            })()
            .map_err(|error| error.to_string())
        })();
        if result.is_err() {
            for (name, _) in &pending[..written] {
                let _ = store.delete(name);
            }
        }
        result
    }
}
