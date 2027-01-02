use crate::{peer::PeerChannel, protocol::Envelope};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    path::Path,
};
mod results;
mod runtime;
pub use results::MAX_ENTRY as MAX_RESULT_ENTRY_BYTES;
pub use runtime::{CommittedResult, Node, ResultRpc, View};

const WAL_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    PreVote,
    PreVoteResponse,
    RequestVote,
    RequestVoteResponse,
    AppendEntries,
    AppendEntriesResponse,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub index: u64,
    pub term: u64,
    pub kind: String,
    pub payload: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub from: String,
    pub to: String,
    pub term: u64,
    #[serde(default)]
    pub previous_index: u64,
    #[serde(default)]
    pub previous_term: u64,
    #[serde(default)]
    pub leader_commit: u64,
    pub entries: Option<Vec<Entry>>,
    #[serde(default)]
    pub granted: bool,
    #[serde(default)]
    pub match_index: i64,
    pub read_context: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub term: u64,
    pub voted_for: Option<String>,
    pub commit_index: u64,
    pub snapshot_index: u64,
    pub snapshot_term: u64,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    Follower,
    Candidate,
    Leader,
}

#[derive(Default)]
pub struct Effects {
    pub messages: Vec<Message>,
    pub committed: Vec<Entry>,
    pub ready_reads: Vec<String>,
    pub snapshots_to_send: BTreeSet<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Membership {
    cluster: String,
    voter: String,
    voters: BTreeSet<String>,
    hash: String,
}

impl Membership {
    pub fn new(cluster: &str, voter: &str, voters: &[String]) -> io::Result<Self> {
        let members: BTreeSet<_> = voters.iter().cloned().collect();
        if cluster.trim().is_empty()
            || !members.contains(voter)
            || members.len() != voters.len()
            || members
                .iter()
                .any(|id| id.trim().is_empty() || id != id.trim() || id.contains(['\r', '\n']))
        {
            return Err(invalid(
                "Raft requires a cluster and unique fixed voters including the local voter.",
            ));
        }
        // .NET ordinal sorting compares UTF-16 code units.
        let mut ordered: Vec<_> = voters.iter().map(String::as_str).collect();
        ordered.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let hash = format!("{:X}", Sha256::digest(ordered.join("\n")));
        Ok(Self {
            cluster: cluster.into(),
            voter: voter.into(),
            voters: members,
            hash,
        })
    }

    pub fn voter(&self) -> &str {
        &self.voter
    }

    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    pub fn voters(&self) -> &BTreeSet<String> {
        &self.voters
    }

    fn quorum(&self) -> usize {
        self.voters.len() / 2 + 1
    }
}

#[derive(Default)]
struct Follower {
    next: u64,
    matched: u64,
    last_contact: Option<u64>,
}

struct ReadBarrier {
    index: u64,
    acknowledged: BTreeSet<String>,
}

pub struct Voter {
    membership: Membership,
    store: Journal,
    state: State,
    role: Role,
    leader: Option<String>,
    election_ms: u64,
    heartbeat_ms: u64,
    last_activity: u64,
    last_heartbeat: u64,
    last_quorum: u64,
    term_start: u64,
    pre_vote: bool,
    votes: BTreeSet<String>,
    followers: BTreeMap<String, Follower>,
    reads: BTreeMap<String, ReadBarrier>,
    failed: bool,
}

impl Voter {
    pub fn open(
        membership: Membership,
        folder: &Path,
        election_ms: u64,
        heartbeat_ms: u64,
    ) -> io::Result<Self> {
        if heartbeat_ms == 0 || election_ms <= heartbeat_ms {
            return Err(invalid("Invalid Raft timers."));
        }
        let (store, state) = Journal::open(folder, &membership)?;
        Ok(Self {
            membership,
            store,
            state,
            role: Role::Follower,
            leader: None,
            election_ms,
            heartbeat_ms,
            last_activity: 0,
            last_heartbeat: 0,
            last_quorum: 0,
            term_start: 0,
            pre_vote: false,
            votes: BTreeSet::new(),
            followers: BTreeMap::new(),
            reads: BTreeMap::new(),
            failed: false,
        })
    }

    pub fn role(&self) -> Role {
        self.role
    }
    pub fn leader(&self) -> Option<&str> {
        self.leader.as_deref()
    }
    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.store.snapshot.as_ref()
    }

    pub fn compact(&mut self, index: u64, result: serde_json::Value) -> io::Result<()> {
        self.check()?;
        if index <= self.state.snapshot_index || index > self.state.commit_index {
            return Err(invalid("Snapshot must cover a new committed index."));
        }
        let term = self
            .term_at(index)
            .ok_or_else(|| invalid("Snapshot index not in the log."))?;
        let snapshot = Snapshot {
            cluster_id: self.membership.cluster.clone(),
            last_included_index: index,
            last_included_term: term,
            result,
            voter_id: self.membership.voter.clone(),
            voters_hash: self.membership.hash.clone(),
        };
        if let Err(error) = self.save_snapshot(snapshot) {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }

    fn install_snapshot(
        &mut self,
        from: &str,
        term: u64,
        mut snapshot: Snapshot,
        now: u64,
    ) -> io::Result<bool> {
        self.check()?;
        if term < self.state.term
            || snapshot.last_included_term == 0
            || snapshot.last_included_term > term
            || !self.membership.voters.contains(from)
            || snapshot.cluster_id != self.membership.cluster
            || snapshot.voters_hash != self.membership.hash
            || snapshot.voter_id != from
        {
            return Ok(false);
        }
        self.become_follower(term, Some(from.into()), now);
        snapshot.voter_id.clone_from(&self.membership.voter);
        self.finish(self.state.commit_index, Effects::default())?;
        if snapshot.last_included_index > self.state.commit_index
            && let Err(error) = self.save_snapshot(snapshot)
        {
            self.failed = true;
            return Err(error);
        }
        Ok(true)
    }

    fn save_snapshot(&mut self, snapshot: Snapshot) -> io::Result<()> {
        self.store.save_snapshot(&snapshot)?;
        let index = snapshot.last_included_index;
        let term = snapshot.last_included_term;
        if self.term_at(index) == Some(term) {
            self.state
                .entries
                .drain(..(index - self.state.snapshot_index) as usize);
        } else {
            self.state.entries.clear();
        }
        self.state.snapshot_index = index;
        self.state.snapshot_term = term;
        self.state.commit_index = self.state.commit_index.max(index);
        self.store.snapshot = Some(snapshot);
        self.store.rotate(&self.membership, &self.state)
    }

    fn snapshot_ack(&mut self, remote: &str, ack: SnapshotAck, now: u64) -> io::Result<Effects> {
        let mut effects = Effects::default();
        if self.role == Role::Leader
            && ack.leader_term == self.state.term
            && ack.index == self.state.snapshot_index
            && let Some(follower) = self.followers.get_mut(remote)
        {
            follower.last_contact = Some(now);
            follower.matched = follower.matched.max(ack.index);
            follower.next = follower.matched + 1;
            self.send_append(remote, None, &mut effects);
        }
        Ok(effects)
    }
    pub fn ready(&self) -> bool {
        self.role == Role::Leader && self.state.commit_index >= self.term_start && !self.failed
    }

    pub fn tick(&mut self, now: u64) -> io::Result<Effects> {
        self.check()?;
        let prior = self.state.commit_index;
        let mut effects = Effects::default();
        if self.role == Role::Leader {
            if now.saturating_sub(self.last_quorum) >= self.election_ms {
                let active = 1 + self
                    .followers
                    .values()
                    .filter(|follower| {
                        follower
                            .last_contact
                            .is_some_and(|time| now.saturating_sub(time) < self.election_ms)
                    })
                    .count();
                if active < self.membership.quorum() {
                    self.become_follower(self.state.term, None, now);
                }
                self.last_quorum = now;
            }
            if self.role == Role::Leader
                && now.saturating_sub(self.last_heartbeat) >= self.heartbeat_ms
            {
                self.broadcast_append(&mut effects);
                self.last_heartbeat = now;
            }
        } else if now.saturating_sub(self.last_activity) >= self.election_ms {
            self.pre_vote = true;
            self.leader = None;
            self.begin_round(Kind::PreVote, now, &mut effects)?;
            if self.votes.len() >= self.membership.quorum() {
                self.elect(now, &mut effects)?;
            }
        }
        self.finish(prior, effects)
    }

    pub fn step(&mut self, message: Message, now: u64) -> io::Result<Effects> {
        self.check()?;
        let prior = self.state.commit_index;
        let mut effects = Effects::default();
        if message.to != self.membership.voter
            || message.from == self.membership.voter
            || !self.membership.voters.contains(&message.from)
        {
            return Ok(effects);
        }
        if !matches!(message.kind, Kind::PreVote | Kind::PreVoteResponse)
            && message.term > self.state.term
        {
            self.become_follower(message.term, None, now);
        }
        match message.kind {
            Kind::PreVote | Kind::RequestVote => self.reply_vote(message, now, &mut effects),
            Kind::PreVoteResponse | Kind::RequestVoteResponse => {
                self.count_vote(message, now, &mut effects)?
            }
            Kind::AppendEntries => self.append_from_leader(message, now, &mut effects),
            Kind::AppendEntriesResponse => self.append_response(message, now, &mut effects),
        }
        self.finish(prior, effects)
    }

    pub fn propose(&mut self, kind: String, payload: String) -> io::Result<Effects> {
        if !self.ready() || kind.trim().is_empty() {
            return Err(invalid("No ready Raft leader or invalid entry."));
        }
        let prior = self.state.commit_index;
        self.append(kind, payload);
        let mut effects = Effects::default();
        self.broadcast_append(&mut effects);
        self.advance_commit(&mut effects);
        self.finish(prior, effects)
    }

    pub fn begin_read(&mut self, context: String) -> io::Result<Effects> {
        if !self.ready() || context.is_empty() || self.reads.contains_key(&context) {
            return Err(invalid("No ready Raft leader or invalid read context."));
        }
        self.reads.insert(
            context.clone(),
            ReadBarrier {
                index: self.state.commit_index,
                acknowledged: [self.membership.voter.clone()].into(),
            },
        );
        let mut effects = Effects::default();
        for peer in self.followers.keys() {
            self.send_append(peer, Some(context.clone()), &mut effects);
        }
        self.finish(self.state.commit_index, effects)
    }

    fn check(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "Raft stopped after a durable write failed.",
            ));
        }
        Ok(())
    }

    fn finish(&mut self, prior: u64, mut effects: Effects) -> io::Result<Effects> {
        if let Err(error) = self.store.persist(&self.membership, &self.state) {
            self.failed = true;
            return Err(error);
        }
        effects.committed.extend_from_slice(
            &self.state.entries[prior.saturating_sub(self.state.snapshot_index) as usize
                ..(self.state.commit_index - self.state.snapshot_index) as usize],
        );
        let quorum = self.membership.quorum();
        self.reads.retain(|context, barrier| {
            let ready =
                barrier.acknowledged.len() >= quorum && self.state.commit_index >= barrier.index;
            if ready {
                effects.ready_reads.push(context.clone());
            }
            !ready
        });
        Ok(effects)
    }

    fn term_at(&self, index: u64) -> Option<u64> {
        if index == self.state.snapshot_index {
            Some(self.state.snapshot_term)
        } else {
            self.state
                .entries
                .get(usize::try_from(index.checked_sub(self.state.snapshot_index + 1)?).ok()?)
                .map(|entry| entry.term)
        }
    }

    fn last(&self) -> u64 {
        self.state.snapshot_index + self.state.entries.len() as u64
    }

    fn message(&self, kind: Kind, to: &str) -> Message {
        Message {
            kind,
            from: self.membership.voter.clone(),
            to: to.into(),
            term: self.state.term,
            previous_index: 0,
            previous_term: 0,
            leader_commit: 0,
            entries: None,
            granted: false,
            match_index: 0,
            read_context: None,
        }
    }

    fn become_follower(&mut self, term: u64, leader: Option<String>, now: u64) {
        if term > self.state.term {
            self.state.term = term;
            self.state.voted_for = None;
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.last_activity = now;
        self.pre_vote = false;
        self.reads.clear();
    }

    fn begin_round(&mut self, kind: Kind, now: u64, effects: &mut Effects) -> io::Result<()> {
        let term = if kind == Kind::PreVote {
            self.state
                .term
                .checked_add(1)
                .ok_or_else(|| invalid("Raft term exhausted."))?
        } else {
            self.state.term
        };
        self.last_activity = now;
        self.votes.clear();
        self.votes.insert(self.membership.voter.clone());
        for voter in self
            .membership
            .voters
            .iter()
            .filter(|voter| **voter != self.membership.voter)
        {
            let mut request = self.message(kind, voter);
            request.term = term;
            request.previous_index = self.last();
            request.previous_term = self.term_at(request.previous_index).unwrap_or(0);
            effects.messages.push(request);
        }
        Ok(())
    }

    fn elect(&mut self, now: u64, effects: &mut Effects) -> io::Result<()> {
        self.pre_vote = false;
        self.role = Role::Candidate;
        self.state.term = self
            .state
            .term
            .checked_add(1)
            .ok_or_else(|| invalid("Raft term exhausted."))?;
        self.state.voted_for = Some(self.membership.voter.clone());
        self.begin_round(Kind::RequestVote, now, effects)?;
        if self.votes.len() >= self.membership.quorum() {
            self.become_leader(now, effects);
        }
        Ok(())
    }

    fn become_leader(&mut self, now: u64, effects: &mut Effects) {
        self.role = Role::Leader;
        self.leader = Some(self.membership.voter.clone());
        self.last_quorum = now;
        self.last_heartbeat = now;
        self.term_start = self.last() + 1;
        self.followers = self
            .membership
            .voters
            .iter()
            .filter(|id| **id != self.membership.voter)
            .map(|id| {
                (
                    id.clone(),
                    Follower {
                        next: self.term_start,
                        last_contact: Some(now),
                        ..Follower::default()
                    },
                )
            })
            .collect();
        self.append("noop".into(), String::new());
        self.broadcast_append(effects);
        self.advance_commit(effects);
    }

    fn reply_vote(&mut self, request: Message, now: u64, effects: &mut Effects) {
        let current = (request.previous_term, request.previous_index)
            >= (self.term_at(self.last()).unwrap_or(0), self.last());
        if request.kind == Kind::PreVote {
            let mut reply = self.message(Kind::PreVoteResponse, &request.from);
            reply.term = request.term;
            reply.granted = current
                && request.term > self.state.term
                && self.role != Role::Leader
                && (self.leader.is_none()
                    || now.saturating_sub(self.last_activity) >= self.election_ms);
            effects.messages.push(reply);
        } else {
            let mut reply = self.message(Kind::RequestVoteResponse, &request.from);
            reply.granted = current
                && request.term == self.state.term
                && self
                    .state
                    .voted_for
                    .as_ref()
                    .is_none_or(|voter| voter == &request.from);
            if reply.granted {
                self.state.voted_for = Some(request.from);
                self.last_activity = now;
            }
            effects.messages.push(reply);
        }
    }

    fn count_vote(&mut self, vote: Message, now: u64, effects: &mut Effects) -> io::Result<()> {
        let acceptable = match vote.kind {
            Kind::PreVoteResponse => {
                self.pre_vote && self.state.term.checked_add(1) == Some(vote.term)
            }
            _ => !self.pre_vote && self.role == Role::Candidate && vote.term == self.state.term,
        };
        if acceptable && vote.granted {
            self.votes.insert(vote.from);
            if self.votes.len() >= self.membership.quorum() {
                if self.pre_vote {
                    self.elect(now, effects)?;
                } else {
                    self.become_leader(now, effects);
                }
            }
        }
        Ok(())
    }

    fn append(&mut self, kind: String, payload: String) {
        self.state.entries.push(Entry {
            index: self.last() + 1,
            term: self.state.term,
            kind,
            payload,
        });
    }

    fn append_message(&self, voter: &str, context: Option<String>) -> Message {
        let mut message = self.message(Kind::AppendEntries, voter);
        message.previous_index = self.followers[voter].next - 1;
        message.previous_term = self.term_at(message.previous_index).unwrap_or(0);
        message.leader_commit = self.state.commit_index;
        message.entries = Some(
            self.state
                .entries
                .iter()
                .skip((message.previous_index - self.state.snapshot_index) as usize)
                .take(8)
                .cloned()
                .collect(),
        );
        message.read_context = context;
        message
    }

    fn broadcast_append(&self, effects: &mut Effects) {
        for peer in self.followers.keys() {
            self.send_append(peer, None, effects);
        }
    }

    fn send_append(&self, voter: &str, context: Option<String>, effects: &mut Effects) {
        if self.followers[voter].next <= self.state.snapshot_index {
            effects.snapshots_to_send.insert(voter.into());
        } else {
            effects.messages.push(self.append_message(voter, context));
        }
    }

    fn append_from_leader(&mut self, message: Message, now: u64, effects: &mut Effects) {
        let mut reply = self.message(Kind::AppendEntriesResponse, &message.from);
        if message.term < self.state.term {
            effects.messages.push(reply);
            return;
        }
        self.become_follower(message.term, Some(message.from), now);
        reply.read_context = message.read_context;
        reply.match_index = message.previous_index.saturating_sub(1).min(self.last()) as i64;
        if self.term_at(message.previous_index) != Some(message.previous_term) {
            effects.messages.push(reply);
            return;
        }
        let entries = message.entries.unwrap_or_default();
        let valid = entries.iter().enumerate().all(|(offset, entry)| {
            let index = message.previous_index.checked_add(offset as u64 + 1);
            index == Some(entry.index)
                && entry.term > 0
                && entry.term <= message.term
                && (entry.index > self.state.commit_index
                    || self
                        .state
                        .entries
                        .get((entry.index - self.state.snapshot_index - 1) as usize)
                        == Some(entry))
        });
        if valid {
            let matched = message.previous_index + entries.len() as u64;
            for entry in entries {
                match self.term_at(entry.index) {
                    Some(term) if term == entry.term => continue,
                    Some(_) => self
                        .state
                        .entries
                        .truncate((entry.index - self.state.snapshot_index - 1) as usize),
                    None => {}
                }
                self.state.entries.push(entry);
            }
            self.state.commit_index = self
                .state
                .commit_index
                .max(message.leader_commit.min(matched));
            reply.granted = true;
            reply.match_index = matched as i64;
        }
        effects.messages.push(reply);
    }

    fn append_response(&mut self, message: Message, now: u64, effects: &mut Effects) {
        if self.role != Role::Leader || message.term != self.state.term {
            return;
        }
        let last = self.last();
        let Some(follower) = self.followers.get_mut(&message.from) else {
            return;
        };
        follower.last_contact = Some(now);
        if let Some(context) = message.read_context
            && let Some(read) = self.reads.get_mut(&context)
        {
            read.acknowledged.insert(message.from.clone());
        }
        let matching = u64::try_from(message.match_index).unwrap_or(0).min(last);
        if message.granted {
            follower.matched = follower.matched.max(matching);
            follower.next = follower.matched + 1;
            self.advance_commit(effects);
        } else {
            follower.next = follower
                .next
                .saturating_sub(1)
                .min(matching + 1)
                .max(follower.matched + 1);
        }
        if !message.granted || self.followers[&message.from].next <= last {
            self.send_append(&message.from, None, effects);
        }
    }

    fn advance_commit(&mut self, effects: &mut Effects) {
        for index in ((self.state.commit_index + 1)..=self.last()).rev() {
            if self.term_at(index) == Some(self.state.term)
                && 1 + self
                    .followers
                    .values()
                    .filter(|follower| follower.matched >= index)
                    .count()
                    >= self.membership.quorum()
            {
                self.state.commit_index = index;
                self.broadcast_append(effects);
                return;
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Record {
    cluster_id: String,
    term: u64,
    voted_for: Option<String>,
    commit_index: u64,
    snapshot_index: u64,
    snapshot_term: u64,
    truncate_from: u64,
    entries: Vec<DiskEntry>,
    voter_id: String,
    voters_hash: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskEntry {
    index: u64,
    term: u64,
    kind: String,
    payload: String,
}

struct Journal {
    file: Option<File>,
    _lock: File,
    last: State,
    wal_path: std::path::PathBuf,
    snapshot_path: std::path::PathBuf,
    snapshot: Option<Snapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Snapshot {
    cluster_id: String,
    pub last_included_index: u64,
    pub last_included_term: u64,
    pub result: serde_json::Value,
    voter_id: String,
    voters_hash: String,
}

impl Snapshot {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, self)?;
        Ok(bytes)
    }

    fn decode(frame: &[u8]) -> io::Result<Self> {
        let (header, payload) = frame
            .split_at_checked(36)
            .ok_or_else(|| invalid("Invalid Raft snapshot frame."))?;
        let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        if length != payload.len()
            || length > WAL_LIMIT
            || Sha256::digest(payload).as_slice() != &header[4..]
        {
            return Err(invalid("Invalid Raft snapshot frame."));
        }
        Ok(serde_json::from_slice(payload)?)
    }
}

fn write_frame(mut output: impl Write, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > WAL_LIMIT {
        return Err(invalid("Raft frame is too large."));
    }
    output.write_all(&(bytes.len() as u32).to_le_bytes())?;
    output.write_all(&Sha256::digest(&bytes))?;
    output.write_all(&bytes)
}

impl Journal {
    fn open(folder: &Path, membership: &Membership) -> io::Result<(Self, State)> {
        fs::create_dir_all(folder)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join("raft.lock"))?;
        lock.try_lock_exclusive()?;
        let wal_path = folder.join("raft.wal");
        let snapshot_path = folder.join("raft.snapshot");
        let backup_wal = folder.join("raft.wal.bak");
        let backup_snapshot = folder.join("raft.snapshot.bak");
        // A missing primary after C# compaction must not look like a new voter.
        if (!wal_path.try_exists()? && (backup_wal.try_exists()? || snapshot_path.try_exists()?))
            || (!snapshot_path.try_exists()? && backup_snapshot.try_exists()?)
        {
            return Err(invalid(
                "A primary Raft storage file is missing and its backup exists.",
            ));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&wal_path)?;
        let snapshot = match fs::read(&snapshot_path) {
            Ok(bytes) => {
                let snapshot = Snapshot::decode(&bytes)?;
                if snapshot.cluster_id != membership.cluster
                    || snapshot.voter_id != membership.voter
                    || snapshot.voters_hash != membership.hash
                {
                    return Err(invalid(
                        "Raft snapshot belongs to another voter configuration.",
                    ));
                }
                Some(snapshot)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut state = State::default();
        let mut valid = 0;
        let total = file.metadata()?.len();
        if total == 0 && backup_wal.try_exists()? {
            return Err(invalid("The Raft WAL is empty and its backup exists."));
        }
        while valid < total {
            if total - valid < 36 {
                break;
            }
            let mut header = [0; 36];
            file.read_exact(&mut header)?;
            let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            if length == 0 || length > WAL_LIMIT {
                return Err(invalid("Invalid Raft WAL frame length."));
            }
            if total - valid - 36 < length as u64 {
                break;
            }
            let mut payload = vec![0; length];
            file.read_exact(&mut payload)?;
            if Sha256::digest(&payload).as_slice() != &header[4..] {
                return Err(invalid("Invalid Raft WAL checksum."));
            }
            let record: Record = serde_json::from_slice(&payload)?;
            if record.cluster_id != membership.cluster
                || record.voter_id != membership.voter
                || record.voters_hash != membership.hash
                || record.snapshot_index < state.snapshot_index
                || record.snapshot_index > record.commit_index
                || record.truncate_from <= record.snapshot_index
                || record.truncate_from
                    > (state.snapshot_index + state.entries.len() as u64).max(record.snapshot_index)
                        + 1
                || record.commit_index < state.commit_index
                || record.term < state.term
                || record.truncate_from <= state.commit_index
            {
                return Err(invalid(
                    "Inconsistent Raft WAL or incompatible snapshot/voter configuration.",
                ));
            }
            state.entries.retain(|entry| {
                entry.index > record.snapshot_index && entry.index < record.truncate_from
            });
            state.snapshot_index = record.snapshot_index;
            state.snapshot_term = record.snapshot_term;
            for entry in record.entries {
                if entry.index != state.snapshot_index + state.entries.len() as u64 + 1
                    || entry.term == 0
                    || entry.term > record.term
                {
                    return Err(invalid("Invalid Raft WAL entry."));
                }
                state.entries.push(Entry {
                    index: entry.index,
                    term: entry.term,
                    kind: entry.kind,
                    payload: entry.payload,
                });
            }
            if record.commit_index > state.snapshot_index + state.entries.len() as u64 {
                return Err(invalid("Invalid Raft WAL commit index."));
            }
            state.term = record.term;
            state.voted_for = record.voted_for;
            state.commit_index = record.commit_index;
            valid = file.stream_position()?;
        }
        let last = state.clone();
        match &snapshot {
            Some(snapshot)
                if snapshot.last_included_index == state.snapshot_index
                    && snapshot.last_included_term == state.snapshot_term => {}
            Some(snapshot)
                if snapshot.last_included_index > state.snapshot_index
                    && snapshot.last_included_term <= state.term =>
            {
                let entry = state
                    .entries
                    .iter()
                    .find(|entry| entry.index == snapshot.last_included_index);
                if entry.is_some_and(|entry| entry.term != snapshot.last_included_term)
                    || (entry.is_none() && state.commit_index > snapshot.last_included_index)
                {
                    return Err(invalid("Raft WAL and snapshot disagree."));
                }
                if entry.is_none() {
                    state.entries.clear();
                } else {
                    state
                        .entries
                        .retain(|entry| entry.index > snapshot.last_included_index);
                }
                state.snapshot_index = snapshot.last_included_index;
                state.snapshot_term = snapshot.last_included_term;
                state.commit_index = state.commit_index.max(state.snapshot_index);
            }
            None if state.snapshot_index == 0 => {}
            _ => {
                return Err(invalid(
                    "Raft snapshot is missing or inconsistent with the WAL.",
                ));
            }
        }
        if total != valid {
            file.set_len(valid)?;
            file.sync_all()?;
        }
        file.seek(io::SeekFrom::End(0))?;
        Ok((
            Self {
                file: Some(file),
                _lock: lock,
                last,
                wal_path,
                snapshot_path,
                snapshot,
            },
            state,
        ))
    }

    fn persist(&mut self, membership: &Membership, state: &State) -> io::Result<()> {
        if state == &self.last {
            return Ok(());
        }
        let unchanged = self
            .last
            .entries
            .iter()
            .filter(|entry| entry.index > state.snapshot_index)
            .zip(&state.entries)
            .take_while(|(a, b)| a == b)
            .count();
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| invalid("Raft WAL is closed."))?;
        write_frame(&mut *file, &Self::record(membership, state, unchanged))?;
        file.sync_all()?;
        self.last.clone_from(state);
        Ok(())
    }

    fn rotate(&mut self, membership: &Membership, state: &State) -> io::Result<()> {
        let folder = self
            .wal_path
            .parent()
            .ok_or_else(|| invalid("Invalid Raft WAL path."))?;
        let mut wal = tempfile::NamedTempFile::new_in(folder)?;
        write_frame(&mut wal, &Self::record(membership, state, 0))?;
        wal.as_file().sync_all()?;
        // The sidecar lock stays held while Windows replaces the closed WAL.
        drop(self.file.take());
        self.file = Some(wal.persist(&self.wal_path).map_err(|error| error.error)?);
        self.last.clone_from(state);
        Ok(())
    }

    fn record(membership: &Membership, state: &State, unchanged: usize) -> Record {
        Record {
            cluster_id: membership.cluster.clone(),
            term: state.term,
            voted_for: state.voted_for.clone(),
            commit_index: state.commit_index,
            snapshot_index: state.snapshot_index,
            snapshot_term: state.snapshot_term,
            truncate_from: state.snapshot_index + unchanged as u64 + 1,
            entries: state.entries[unchanged..]
                .iter()
                .map(|entry| DiskEntry {
                    index: entry.index,
                    term: entry.term,
                    kind: entry.kind.clone(),
                    payload: entry.payload.clone(),
                })
                .collect(),
            voter_id: membership.voter.clone(),
            voters_hash: membership.hash.clone(),
        }
    }

    fn save_snapshot(&self, snapshot: &Snapshot) -> io::Result<()> {
        let folder = self
            .snapshot_path
            .parent()
            .ok_or_else(|| invalid("Invalid snapshot path."))?;
        let mut staged = tempfile::NamedTempFile::new_in(folder)?;
        write_frame(&mut staged, snapshot)?;
        staged.as_file().sync_all()?;
        staged
            .persist(&self.snapshot_path)
            .map_err(|error| error.error)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotChunk {
    leader_term: u64,
    index: u64,
    last_included_term: u64,
    offset: usize,
    data_base64: String,
    done: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotAck {
    leader_term: u64,
    index: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    cluster_id: String,
    voter_id: String,
    voters_hash: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Wire<T> {
    cluster_id: String,
    voters_hash: String,
    data: T,
}

pub struct Link {
    channel: PeerChannel,
    membership: Membership,
    remote: String,
}

impl Link {
    pub async fn connect(
        mut channel: PeerChannel,
        membership: Membership,
        remote: &str,
    ) -> io::Result<Self> {
        if remote == membership.voter || !membership.voters.contains(remote) {
            return Err(invalid("Unknown Raft voter."));
        }
        let open = Open {
            cluster_id: membership.cluster.clone(),
            voter_id: membership.voter.clone(),
            voters_hash: membership.hash.clone(),
        };
        channel.send(Envelope::new("raft_open", &open)?).await?;
        let reply = channel
            .receive()
            .await?
            .ok_or_else(|| invalid("Raft voter disconnected."))?;
        if reply.kind != "raft_accepted" || reply.payload["accepted"] != true {
            return Err(invalid("Remote voter rejected the Raft membership."));
        }
        Ok(Self {
            channel,
            membership,
            remote: remote.into(),
        })
    }

    pub async fn accept(
        mut channel: PeerChannel,
        first: Envelope,
        membership: Membership,
    ) -> io::Result<Self> {
        let open = (first.kind == "raft_open")
            .then(|| first.decode::<Open>())
            .transpose()?;
        let remote = open
            .filter(|open| {
                open.cluster_id == membership.cluster
                    && open.voters_hash == membership.hash
                    && open.voter_id != membership.voter
                    && membership.voters.contains(&open.voter_id)
            })
            .map(|open| open.voter_id);
        channel
            .send(Envelope::new(
                "raft_accepted",
                &serde_json::json!({"accepted":remote.is_some()}),
            )?)
            .await?;
        Ok(Self {
            channel,
            membership,
            remote: remote.ok_or_else(|| invalid("Rejected Raft membership."))?,
        })
    }

    pub async fn send(&mut self, data: Message) -> io::Result<()> {
        self.channel
            .send(Self::encode_frame(data, &self.membership, &self.remote)?)
            .await
    }

    pub async fn receive(&mut self) -> io::Result<Option<Message>> {
        let Some(frame) = self.channel.receive().await? else {
            return Ok(None);
        };
        Self::decode_frame(frame, &self.membership, &self.remote).map(Some)
    }

    fn encode_frame(data: Message, membership: &Membership, remote: &str) -> io::Result<Envelope> {
        if data.from != membership.voter || data.to != remote {
            return Err(invalid("Invalid Raft destination."));
        }
        Ok(Envelope::new(
            "raft_message",
            &Wire {
                cluster_id: membership.cluster.clone(),
                voters_hash: membership.hash.clone(),
                data,
            },
        )?)
    }

    fn decode_frame(frame: Envelope, membership: &Membership, remote: &str) -> io::Result<Message> {
        if frame.kind != "raft_message" {
            return Err(invalid("Unsupported Raft frame."));
        }
        let wire: Wire<Message> = frame.decode()?;
        if wire.cluster_id != membership.cluster
            || wire.voters_hash != membership.hash
            || wire.data.from != remote
            || wire.data.to != membership.voter
        {
            return Err(invalid("Invalid Raft sender or cluster."));
        }
        Ok(wire.data)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
