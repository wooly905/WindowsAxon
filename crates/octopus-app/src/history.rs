use crate::chat::{Chat, markdown};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tauri::State;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    time: Timestamp,
    direction: String,
    local_node: String,
    peer_node: Option<String>,
    prompt: String,
    response: String,
    status: String,
    steps: usize,
    tools: Vec<String>,
}

#[derive(Serialize)]
pub struct Turn {
    prompt: String,
    html: String,
    status: String,
    time: String,
}

fn daily(folder: &Path, time: Timestamp) -> PathBuf {
    let date = time.to_zoned(TimeZone::system()).strftime("%Y%m%d");
    folder.join("logs").join(format!("chat-{date}.jsonl"))
}

pub(crate) fn append(
    folder: &Path,
    node: &str,
    peer: Option<&str>,
    prompt: &str,
    response: &str,
    status: &str,
    tools: Vec<String>,
) -> io::Result<()> {
    let entry = Entry {
        time: Timestamp::now(),
        direction: if peer.is_some() { "outgoing" } else { "local" }.into(),
        local_node: node.into(),
        peer_node: peer.map(str::to_owned),
        prompt: redact(prompt),
        response: redact(response),
        status: status.into(),
        steps: tools.len(),
        tools,
    };
    let path = daily(folder, entry.time);
    fs::create_dir_all(path.parent().unwrap())?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut bytes = serde_json::to_vec(&entry)?;
    bytes.push(b'\n');
    file.write_all(&bytes)
}

fn redact(text: &str) -> String {
    static CARD: OnceLock<regex::Regex> = OnceLock::new();
    let card = CARD.get_or_init(|| {
        regex::Regex::new(r"\p{Nd}(?:[ -]?\p{Nd}){12,}").expect("valid digit pattern")
    });
    card.replace_all(text, |matches: &regex::Captures<'_>| {
        let source = &matches[0];
        let units: Vec<char> = source
            .chars()
            .filter(|ch| !matches!(ch, ' ' | '-'))
            .collect();
        let digits: Option<Vec<u32>> = units
            .into_iter()
            .map(|unit| {
                unit.to_digit(10).or_else(|| {
                    ('０'..='９')
                        .contains(&unit)
                        .then(|| unit as u32 - '０' as u32)
                })
            })
            .collect();
        if digits.is_none_or(|digits| (13..=19).any(|len| digits.windows(len).any(luhn))) {
            "[card number removed]".into()
        } else {
            source.to_owned()
        }
    })
    .into_owned()
}

fn luhn(digits: &[u32]) -> bool {
    digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            let digit = digit * if index % 2 == 0 { 1 } else { 2 };
            if digit > 9 { digit - 9 } else { digit }
        })
        .sum::<u32>()
        .is_multiple_of(10)
}

#[tauri::command]
pub async fn chat_history(chat: State<'_, Chat>) -> Result<Vec<Turn>, String> {
    let folder = chat.profile.folder.clone();
    tokio::task::spawn_blocking(move || read(&folder).map_err(|error| error.to_string()))
        .await
        .map_err(|error| error.to_string())?
}

fn read(folder: &Path) -> io::Result<Vec<Turn>> {
    let now = Timestamp::now();
    let cutoff = now - SignedDuration::from_hours(8);
    let mut turns = std::collections::VecDeque::new();
    let today = daily(folder, now);
    let earlier = daily(folder, cutoff);
    for path in [earlier, today.clone()]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
    {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for line in BufReader::new(file).lines() {
            let line = line?;
            if let Ok(entry) = serde_json::from_str::<Entry>(&line)
                && entry.time >= cutoff
            {
                if turns.len() == 250 {
                    turns.pop_front();
                }
                turns.push_back(Turn {
                    prompt: redact(&entry.prompt),
                    html: markdown(&redact(&entry.response)),
                    status: entry.status,
                    time: entry
                        .time
                        .to_zoned(TimeZone::system())
                        .strftime("%H:%M")
                        .to_string(),
                });
            }
        }
    }
    Ok(turns.into())
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn masks_card_numbers_before_history_is_exposed() {
        assert_eq!(
            redact("test 4111 1111 1111 1111"),
            "test [card number removed]"
        );
        assert_eq!(redact("date 2027-01-01"), "date 2027-01-01");
    }
}
