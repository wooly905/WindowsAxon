use super::{Entry, Snapshot, State, invalid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::VecDeque, io};

const MAX_SESSIONS: usize = 1024;
pub const MAX_ENTRY: usize = 64 * 1024;
pub(super) const SNAPSHOT_INTERVAL: u64 = 64;

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct LatestResult {
    result_json: Option<String>,
    result_index: u64,
    sessions: VecDeque<Session>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Session {
    client_id: u64,
    last_sequence: u64,
    last_response: Option<StoredResponse>,
    startup_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredResponse {
    success: bool,
    index: u64,
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Publish {
    pub client_id: u64,
    pub sequence: u64,
    pub result: Value,
}

pub(super) enum PublishStatus {
    Accepted(u64),
    Next,
    Rejected(&'static str),
}

impl LatestResult {
    pub fn recover(state: &State, snapshot: Option<&Snapshot>) -> io::Result<Self> {
        let mut latest: Self = match snapshot {
            Some(snapshot) => serde_json::from_value(snapshot.result.clone())?,
            None => Self::default(),
        };
        for entry in state
            .entries
            .iter()
            .take_while(|entry| entry.index <= state.commit_index)
        {
            latest.apply(entry)?;
        }
        Ok(latest)
    }

    pub fn snapshot(&self) -> io::Result<Value> {
        Ok(serde_json::to_value(self)?)
    }

    pub fn client_id(&self, startup: &str) -> Option<u64> {
        self.sessions
            .iter()
            .find(|session| session.startup_id.as_deref() == Some(startup))
            .map(|session| session.client_id)
    }

    pub fn latest(&self) -> io::Result<Value> {
        Ok(json!({"result":self.committed()?.map(|(_, value)| value)}))
    }

    pub fn committed(&self) -> io::Result<Option<(u64, Value)>> {
        self.result_json
            .as_deref()
            .map(|json| serde_json::from_str(json).map(|value| (self.result_index, value)))
            .transpose()
            .map_err(Into::into)
    }

    pub fn publish_status(&self, request: &Publish) -> PublishStatus {
        let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.client_id == request.client_id)
        else {
            return PublishStatus::Rejected("SESSION_EXPIRED");
        };
        match request.sequence.cmp(&session.last_sequence) {
            std::cmp::Ordering::Less => PublishStatus::Rejected("STALE_SEQUENCE"),
            std::cmp::Ordering::Equal => session
                .last_response
                .as_ref()
                .filter(|response| response.success)
                .map_or(PublishStatus::Rejected("RESULT_UNKNOWN"), |response| {
                    PublishStatus::Accepted(response.index)
                }),
            std::cmp::Ordering::Greater
                if session.last_sequence.checked_add(1) == Some(request.sequence) =>
            {
                PublishStatus::Next
            }
            _ => PublishStatus::Rejected("RESULT_UNKNOWN"),
        }
    }

    fn apply(&mut self, entry: &Entry) -> io::Result<()> {
        match entry.kind.as_str() {
            "noop" => {}
            "register" => {
                if self
                    .sessions
                    .iter()
                    .any(|session| session.client_id == entry.index)
                    || (!entry.payload.is_empty() && self.client_id(&entry.payload).is_some())
                {
                    return Ok(());
                }
                self.sessions.push_back(Session {
                    client_id: entry.index,
                    last_sequence: 0,
                    last_response: None,
                    startup_id: Some(entry.payload.clone()),
                });
                if self.sessions.len() > MAX_SESSIONS {
                    self.sessions.pop_front();
                }
            }
            "publish" => {
                let publish: Publish = serde_json::from_str(&entry.payload)?;
                let Some(position) = self
                    .sessions
                    .iter()
                    .position(|session| session.client_id == publish.client_id)
                else {
                    return Ok(());
                };
                let last = self.sessions[position].last_sequence;
                if publish.sequence > last && last.checked_add(1) != Some(publish.sequence) {
                    return Ok(());
                }
                let mut session = self
                    .sessions
                    .remove(position)
                    .expect("position came from sessions");
                if publish.sequence > last {
                    self.result_json = Some(serde_json::to_string(&publish.result)?);
                    self.result_index = entry.index;
                    session.last_sequence = publish.sequence;
                    session.last_response = Some(StoredResponse {
                        success: true,
                        index: entry.index,
                        error: None,
                    });
                }
                self.sessions.push_back(session);
            }
            _ => {
                return Err(invalid(
                    "Committed log contains an entry outside the result state machine.",
                ));
            }
        }
        Ok(())
    }
}
