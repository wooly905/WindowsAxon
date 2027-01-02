use super::{access, registry, schedule, settings};
use crate::{CHANGE, NoArgs, READ, ToolResult, ToolSet, error};
use jiff::{SignedDuration, Timestamp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

static MUTATION: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub(super) struct Journal {
    folder: Option<PathBuf>,
    session: Arc<str>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Entry {
    id: String,
    time: Timestamp,
    session: String,
    kind: String,
    tool: String,
    target: String,
    previous_value: Option<String>,
    new_value: Option<String>,
}

pub(super) struct Writer<'a> {
    file: File,
    session: &'a str,
}

#[derive(Deserialize, JsonSchema)]
struct UndoArgs {
    id: Option<String>,
    #[serde(default)]
    force: bool,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal) {
    let view = journal.clone();
    set.sync(
        "undo_list",
        "List settings and task changes in the last seven days.",
        READ,
        move |_: NoArgs| view.list(),
    );
    set.sync(
        "undo_last",
        "Undo the latest reversible change or one selected by ID.",
        CHANGE,
        move |args: UndoArgs| journal.undo(args),
    );
}

impl Journal {
    pub(super) fn new(folder: Option<PathBuf>) -> Self {
        let folder = folder.or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("WindowsAxon"))
        });
        Self {
            folder,
            session: Uuid::new_v4().simple().to_string().into(),
        }
    }

    pub(super) fn data_folder(&self) -> Result<&std::path::Path, String> {
        self.folder
            .as_deref()
            .ok_or_else(|| "The WindowsAxon data folder is unavailable.".into())
    }

    pub(super) fn session(&self) -> &str {
        &self.session
    }

    fn path(&self) -> Result<PathBuf, String> {
        Ok(self.data_folder()?.join("undo").join("journal.jsonl"))
    }
    pub(super) fn transaction<T>(
        &self,
        operation: impl FnOnce(&mut Writer<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let _lock = MUTATION.lock().map_err(error)?;
        let path = self.path()?;
        fs::create_dir_all(path.parent().unwrap()).map_err(error)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(path)
            .map_err(error)?;
        let mut writer = Writer {
            file,
            session: &self.session,
        };
        operation(&mut writer)
    }

    fn list(&self) -> ToolResult {
        let _lock = MUTATION.lock().map_err(error)?;
        let file = match File::open(self.path()?) {
            Ok(file) => file,
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
                return Ok(no_changes());
            }
            Err(failure) => return Err(error(failure)),
        };
        let entries = entries(file)?;
        if entries.is_empty() {
            return Ok(no_changes());
        }
        let mut output = String::new();
        for entry in &entries {
            let superseded = if newest(&entries, entry) {
                ""
            } else {
                " (superseded)"
            };
            let time = entry
                .time
                .to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M");
            output.push_str(&format!(
                "{} {time} {} {}: {} -> {}{superseded}\n",
                entry.id,
                entry.tool,
                entry.target,
                entry.previous_value.as_deref().unwrap_or_default(),
                entry.new_value.as_deref().unwrap_or_default()
            ));
        }
        Ok(output)
    }

    fn undo(&self, args: UndoArgs) -> ToolResult {
        self.transaction(|writer| {
            let entries = entries(writer.file.try_clone().map_err(error)?)?;
            let selected = match args.id {
                Some(ref id) => entries.iter().find(|entry| entry.id == *id),
                None => entries.iter().find(|entry| supports(entry) && newest(&entries, entry)),
            };
            let Some(entry) = selected else {
                return Ok(args.id.map_or_else(|| "There is no change to undo.".into(), |id| format!("No change with ID {id} in the last 7 days.")));
            };
            if !newest(&entries, entry) {
                return Ok(format!("This change is superseded by a later change to {}. Undo the newest change first.", entry.target));
            }
            if !supports(entry) { return Ok(format!("WindowsAxon cannot undo {}.", entry.tool)); }
            let current = read_current(entry)?;
            if !args.force && !same_value(entry, current.as_deref(), entry.new_value.as_deref()) {
                return Ok(format!("This setting was changed after WindowsAxon changed it. Current: {}. To restore {} anyway, call undo_last with force=true.",
                    current.as_deref().unwrap_or_default(), entry.previous_value.as_deref().unwrap_or_default()));
            }
            let mutation = restore(entry, entry.previous_value.as_deref());
            let actual = read_current(entry)?;
            if mutation.is_ok() || actual != current {
                writer.record(&entry.kind, "undo_last", &entry.target, current, actual)?;
            }
            mutation?;
            Ok(format!("Restored {} to {}.", entry.target, entry.previous_value.as_deref().unwrap_or_default()))
        })
    }
}

impl Writer<'_> {
    pub(super) fn record(
        &mut self,
        kind: &str,
        tool: &str,
        target: &str,
        before: Option<String>,
        after: Option<String>,
    ) -> Result<(), String> {
        let entry = Entry {
            id: Uuid::new_v4().simple().to_string()[..8].to_string(),
            time: Timestamp::now(),
            session: self.session.into(),
            kind: kind.into(),
            tool: tool.into(),
            target: target.into(),
            previous_value: before,
            new_value: after,
        };
        let mut bytes = serde_json::to_vec(&entry).map_err(error)?;
        bytes.push(b'\n');
        self.file.write_all(&bytes).map_err(error)?;
        self.file.sync_data().map_err(error)
    }
}

fn entries(file: File) -> Result<Vec<Entry>, String> {
    use std::io::{Seek, SeekFrom};
    let mut file = file;
    file.seek(SeekFrom::Start(0)).map_err(error)?;
    let cutoff = Timestamp::now() - SignedDuration::from_hours(24 * 7);
    let mut entries = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(error)?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Entry = serde_json::from_str(&line).map_err(error)?;
        if entry.time >= cutoff {
            entries.push(entry);
        }
    }
    entries.reverse();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.time));
    Ok(entries)
}

fn newest(entries: &[Entry], entry: &Entry) -> bool {
    entries
        .iter()
        .find(|earlier| {
            earlier.kind == entry.kind
                && match entry.kind.as_str() {
                    "scheduled_task" => earlier.target.eq_ignore_ascii_case(&entry.target),
                    "registry" => {
                        let equal = |value: &str| {
                            serde_json::from_str::<Vec<String>>(value)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|part| part.to_lowercase())
                                .collect::<Vec<_>>()
                        };
                        equal(&earlier.target) == equal(&entry.target)
                    }
                    _ => earlier.target == entry.target,
                }
        })
        .is_some_and(|newest| newest.id == entry.id)
}

fn supports(entry: &Entry) -> bool {
    matches!(
        entry.kind.as_str(),
        "scheduled_task" | "settings" | "registry" | "acl"
    )
}

fn same_value(entry: &Entry, current: Option<&str>, expected: Option<&str>) -> bool {
    if entry.kind == "settings" {
        settings::matches(&entry.target, current, expected)
    } else {
        current == expected
    }
}

fn read_current(entry: &Entry) -> Result<Option<String>, String> {
    match entry.kind.as_str() {
        "scheduled_task" => schedule::current(&entry.target),
        "registry" => registry::current(&entry.target),
        "acl" => access::current(&entry.target).map(Some),
        _ => settings::current(&entry.target),
    }
}

fn restore(entry: &Entry, value: Option<&str>) -> Result<(), String> {
    match entry.kind.as_str() {
        "scheduled_task" => schedule::restore(&entry.target, value),
        "registry" => registry::restore(&entry.target, value),
        "acl" => access::restore(&entry.target, value),
        _ => settings::restore(&entry.target, value),
    }
}

fn no_changes() -> String {
    "WindowsAxon made no changes in the last 7 days.".into()
}
