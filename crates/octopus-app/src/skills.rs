use crate::chat::Chat;
use octopus_core::{
    agent::{Agent, AgentError},
    approval::{RiskLevel, ToolRisk},
    chat::ToolDefinition,
};
use serde::Serialize;
use serde_json::json;
use std::{
    fs,
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use tauri::State;

const MAX_BYTES: u64 = 256 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    name: String,
    description: String,
    built_in: bool,
}

fn name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && octopus_mesh::hub_file::valid_name(name)
}

fn built_in() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|path| path.with_file_name("skills"))
}

fn file(root: &Path, name: &str) -> Result<PathBuf, String> {
    if !name_is_valid(name) {
        return Err(
            "Enter a skill name using lowercase letters, digits, and single hyphens.".into(),
        );
    }
    Ok(root.join(name).join("SKILL.md"))
}

fn plain(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if meta.file_attributes() & 0x400 != 0 {
        return Err("Skill folders and files cannot be reparse points.".into());
    }
    Ok(())
}

fn load(root: &Path, name: &str) -> Result<String, String> {
    let file = file(root, name)?;
    for path in [root, file.parent().unwrap(), &file] {
        plain(path)?;
    }
    let handle = fs::File::open(file).map_err(|error| error.to_string())?;
    let mut source = String::new();
    handle
        .take(MAX_BYTES + 1)
        .read_to_string(&mut source)
        .map_err(|error| error.to_string())?;
    if source.len() as u64 > MAX_BYTES {
        return Err("Skill text exceeds 256 KiB.".into());
    }
    Ok(source)
}

fn parse(source: &str) -> Result<(&str, &str, &str), String> {
    let content = source
        .strip_prefix("---\r\n")
        .or_else(|| source.strip_prefix("---\n"))
        .ok_or("Skill text must begin with YAML frontmatter.")?;
    let mut end = None;
    let mut index = 0;
    for line in content.split_inclusive('\n') {
        if line.trim_end_matches(['\n', '\r']) == "---" {
            end = Some((index, index + line.len()));
            break;
        }
        index += line.len();
    }
    let (end, start) = end.ok_or("Close the skill frontmatter with '---'.")?;
    let fields = &content[..end];
    let field = |key| {
        fields
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(|value| value.trim().trim_matches(['"', '\'']))
            .filter(|value| !value.is_empty())
    };
    let name = field("name:")
        .filter(|name| name_is_valid(name))
        .ok_or("Enter a valid skill name.")?;
    let description = field("description:").ok_or("Enter a skill description.")?;
    let body = content[start..].trim();
    if body.is_empty() {
        return Err("Enter the skill instructions.".into());
    }
    Ok((name, description, body))
}

fn catalog(profile: &Path) -> Vec<Skill> {
    let roots = built_in()
        .map(|folder| (folder, true))
        .into_iter()
        .chain([(profile.join("skills"), false)]);
    let mut found = std::collections::BTreeMap::new();
    for (folder, built_in) in roots {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| name_is_valid(name)) else {
                continue;
            };
            let description = load(&folder, name)
                .and_then(|source| {
                    let (actual, description, _) = parse(&source)?;
                    if actual != name {
                        return Err("The folder and skill name must match.".into());
                    }
                    Ok(description.to_owned())
                })
                .unwrap_or_else(|error| error);
            found.entry(name.to_owned()).or_insert(Skill {
                name: name.into(),
                description,
                built_in,
            });
        }
    }
    found.into_values().collect()
}

pub(crate) fn register(agent: &mut Agent<'_>, profile: PathBuf) -> Result<(), AgentError> {
    let available = catalog(&profile);
    if available.is_empty() {
        return Ok(());
    }
    let options: Vec<_> = available
        .iter()
        .take(100)
        .map(|skill| format!("- {}: {}", skill.name, skill.description))
        .collect();
    agent.push_system(&format!("Load a matching personal or built-in skill with load_skill before following its workflow.\n{}", options.join("\n")));
    agent.add_tool(
        ToolDefinition {
            name: "load_skill".into(),
            description: "Read instructions for a named WindowsAxon skill.".into(),
            parameters: json!({"type": "object", "properties": {"skillName": {"type": "string"}},
                "required": ["skillName"], "additionalProperties": false}),
        },
        ToolRisk {
            level: RiskLevel::Read,
            outbound: false,
            policy_driven: false,
        },
        Box::new(move |call| {
            let root = profile.clone();
            Box::pin(async move {
                let name = call
                    .arguments
                    .get("skillName")
                    .and_then(|name| name.as_str())
                    .ok_or("skillName is required.")?;
                let source = load_named(&root, name)?;
                let (actual, _, body) = parse(&source)?;
                if actual != name {
                    return Err("The skill name does not match its folder.".into());
                }
                Ok(body.into())
            })
        }),
    )
}

fn load_named(profile: &Path, name: &str) -> Result<String, String> {
    if !name_is_valid(name) {
        return Err("Invalid skill name.".into());
    }
    if let Some(root) = built_in()
        && root.join(name).exists()
    {
        return load(&root, name);
    }
    load(&profile.join("skills"), name)
}

#[tauri::command]
pub fn skill_list(chat: State<'_, Chat>) -> Vec<Skill> {
    catalog(&chat.profile.folder)
}

#[tauri::command]
pub fn skill_read(chat: State<'_, Chat>, name: String) -> Result<String, String> {
    load_named(&chat.profile.folder, &name)
}

#[tauri::command]
pub fn skill_save(
    chat: State<'_, Chat>,
    name: String,
    source: String,
    replace: bool,
) -> Result<(), String> {
    if source.len() as u64 > MAX_BYTES || parse(&source)?.0 != name {
        return Err("The source must fit the size limit and match the folder name.".into());
    }
    if built_in().is_some_and(|root| root.join(&name).exists()) {
        return Err("Built-in skills are read-only.".into());
    }
    let root = chat.profile.folder.join("skills");
    let path = file(&root, &name)?;
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    plain(&root)?;
    let folder = path.parent().unwrap();
    if replace {
        plain(folder)?;
        plain(&path)?;
    } else {
        fs::create_dir(folder).map_err(|error| error.to_string())?;
    }
    let result = (|| -> io::Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(folder)?;
        staged.write_all(source.as_bytes())?;
        staged.as_file().sync_all()?;
        if replace {
            staged.persist(&path)?;
        } else {
            staged.persist_noclobber(&path)?;
        }
        Ok(())
    })();
    if result.is_err() && !replace {
        let _ = fs::remove_dir(folder);
    }
    result.map_err(|error| error.to_string())
}

#[tauri::command]
pub fn skill_delete(chat: State<'_, Chat>, name: String) -> Result<(), String> {
    let root = chat.profile.folder.join("skills");
    let path = file(&root, &name)?;
    plain(&root)?;
    plain(path.parent().unwrap())?;
    let trash = chat.profile.folder.join("skills-trash");
    fs::create_dir_all(&trash).map_err(|error| error.to_string())?;
    plain(&trash)?;
    fs::rename(
        path.parent().unwrap(),
        trash.join(format!("{name}-{}", uuid::Uuid::new_v4().simple())),
    )
    .map_err(|error| error.to_string())
}
