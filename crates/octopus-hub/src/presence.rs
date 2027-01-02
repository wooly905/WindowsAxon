use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct Presence {
    path: Option<PathBuf>,
    online_history: BTreeMap<String, Seen>,
    expired: BTreeMap<String, Expired>,
    dirty: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Seen {
    name: String,
    last_seen_utc: Timestamp,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expired {
    name: String,
    pruned_at_utc: Timestamp,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Entry {
    Current(Seen),
    Legacy(String),
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Stored {
    nodes: Vec<Entry>,
    expired_nodes: Vec<Expired>,
    expired_names: Vec<String>,
}

impl Presence {
    pub(crate) fn load(path: PathBuf) -> io::Result<Self> {
        let mut presence = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(presence),
            Err(error) => return Err(error),
        };
        let stored: Stored =
            serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data))?;
        let now = Timestamp::now();
        for entry in stored.nodes {
            let mut entry = match entry {
                Entry::Current(entry) => entry,
                Entry::Legacy(name) => {
                    presence.dirty = true;
                    Seen {
                        name,
                        last_seen_utc: now,
                    }
                }
            };
            entry.name = entry.name.trim().into();
            if !entry.name.is_empty() {
                let key = entry.name.to_lowercase();
                if presence
                    .online_history
                    .get(&key)
                    .is_none_or(|old| old.last_seen_utc < entry.last_seen_utc)
                {
                    presence.online_history.insert(key, entry);
                }
            }
        }
        for record in stored
            .expired_nodes
            .into_iter()
            .chain(stored.expired_names.into_iter().map(|name| Expired {
                name,
                pruned_at_utc: now,
            }))
        {
            let key = record.name.trim().to_lowercase();
            if !key.is_empty() && !presence.online_history.contains_key(&key) {
                presence.expired.insert(key, record);
            }
        }
        Ok(presence)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.online_history
            .values()
            .map(|entry| entry.name.as_str())
    }

    pub(crate) fn expired(&self) -> impl Iterator<Item = &str> {
        self.expired.values().map(|entry| entry.name.as_str())
    }

    pub(crate) fn touch(&mut self, name: &str, now: Timestamp) {
        let key = name.to_lowercase();
        self.expired.remove(&key);
        self.online_history.insert(
            key,
            Seen {
                name: name.into(),
                last_seen_utc: now,
            },
        );
        self.dirty = true;
    }

    pub(crate) fn prune(&mut self, now: Timestamp) -> bool {
        let mut changed = false;
        let seconds = now.as_second();
        self.online_history.retain(|key, seen| {
            if seconds - seen.last_seen_utc.as_second() > 10 * 24 * 60 * 60 {
                self.expired.insert(
                    key.clone(),
                    Expired {
                        name: seen.name.clone(),
                        pruned_at_utc: now,
                    },
                );
                changed = true;
                false
            } else {
                true
            }
        });
        let before = self.expired.len();
        self.expired
            .retain(|_, expired| seconds - expired.pruned_at_utc.as_second() <= 8 * 60 * 60);
        changed |= before != self.expired.len();
        self.dirty |= changed;
        changed
    }

    pub(crate) fn save(&mut self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if !self.dirty {
            return Ok(());
        }
        let folder = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(folder)?;
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        serde_json::to_writer_pretty(
            &mut file,
            &serde_json::json!({
                "nodes": self.online_history.values().collect::<Vec<_>>(),
                "expiredNodes": self.expired.values().collect::<Vec<_>>()
            }),
        )?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_csharp_history_and_round_trips_new_and_expired_names() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("known-nodes.json");
        fs::write(
            &path,
            br#"{"nodes":[{"name":"Old","lastSeenUtc":"2000-01-01T00:00:00+00:00"},"Legacy"]}"#,
        )
        .unwrap();
        let mut presence = Presence::load(path.clone()).unwrap();
        let now = Timestamp::now();
        presence.touch("New", now);
        assert!(presence.prune(now));
        presence.save().unwrap();
        let recovered = Presence::load(path).unwrap();
        assert_eq!(recovered.names().collect::<Vec<_>>(), ["Legacy", "New"]);
        assert_eq!(recovered.expired().collect::<Vec<_>>(), ["Old"]);
    }
}
