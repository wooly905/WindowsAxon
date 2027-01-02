use crate::{CHANGE, READ, SENSITIVE, ToolResult, ToolSet, error, json_result};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
};

#[derive(Deserialize, JsonSchema)]
pub(crate) struct PathArg {
    pub path: PathBuf,
}

#[derive(Deserialize, JsonSchema)]
struct ListArgs {
    path: PathBuf,
    #[serde(default)]
    sort: Sort,
    #[serde(default = "default_limit")]
    limit: i32,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Sort {
    #[default]
    Name,
    Size,
    Date,
}

fn default_limit() -> i32 {
    50
}
fn glob_default() -> String {
    "*".into()
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct FindArgs {
    root: PathBuf,
    #[serde(default = "glob_default")]
    pattern: String,
    #[serde(default)]
    minimum_size: i64,
    modified_after: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct MoveArgs {
    source: PathBuf,
    destination: PathBuf,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct DirectoryEntry {
    full_name: PathBuf,
    folder: bool,
    size: u64,
    last_write_time_utc: Timestamp,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileMatch {
    full_name: PathBuf,
    length: u64,
    last_write_time_utc: Timestamp,
}

pub(crate) fn register(set: &mut ToolSet, skills: Option<PathBuf>) {
    set.sync(
        "fs_list_dir",
        "List files and folders by name, size, or date. Maximum 200 entries.",
        READ,
        list,
    );
    set.sync(
        "fs_find_files",
        "Find files using filename, size, and modified date filters. Maximum 200 results.",
        READ,
        find,
    );
    set.sync(
        "fs_read_text",
        "Read at most 20 KB of text. Credential paths and binary files are refused.",
        SENSITIVE,
        |args: PathArg| read_text(&args.path),
    );
    let copy_skills = skills.clone();
    set.sync(
        "fs_copy",
        "Copy one file without overwriting its destination.",
        CHANGE,
        move |args: MoveArgs| {
            let source = absolute(&args.source)?;
            let destination = writable(&args.destination, copy_skills.as_deref())?;
            copy(&source, &destination)?;
            Ok("Copied file.".into())
        },
    );
    #[cfg(windows)]
    {
        set.sync(
            "acl_get",
            "Read the owner and access rules of a file or folder.",
            READ,
            |args: PathArg| crate::windows::acl(&absolute(&args.path)?),
        );
        let move_skills = skills.clone();
        set.sync(
            "fs_move",
            "Move one file or folder without overwriting its destination.",
            CHANGE,
            move |args: MoveArgs| {
                let source = writable(&args.source, move_skills.as_deref())?;
                let destination = writable(&args.destination, move_skills.as_deref())?;
                crate::windows::file_move(&source, &destination)?;
                Ok("Moved.".into())
            },
        );
        let delete_skills = skills.clone();
        set.sync(
            "fs_delete",
            "Send one file or folder to the Windows Recycle Bin. No automatic undo.",
            crate::DANGER,
            move |args: PathArg| {
                let path = writable(&args.path, delete_skills.as_deref())?;
                if path.parent().is_none() {
                    return Err("A drive root cannot be deleted.".into());
                }
                crate::windows::recycle(&path)?;
                Ok("Sent to Recycle Bin.".into())
            },
        );
    }
    set.sync(
        "fs_create_dir",
        "Create a directory and missing parent directories.",
        CHANGE,
        move |args: PathArg| {
            let path = writable(&args.path, skills.as_deref())?;
            fs::create_dir_all(path).map_err(error)?;
            Ok("Created directory.".into())
        },
    );
}

fn list(args: ListArgs) -> ToolResult {
    let root = absolute(&args.path)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(root).map_err(error)? {
        let entry = entry.map_err(error)?;
        let metadata = fs::metadata(entry.path()).map_err(error)?;
        entries.push((
            entry.file_name().to_string_lossy().to_lowercase(),
            DirectoryEntry {
                full_name: entry.path(),
                folder: metadata.is_dir(),
                size: if metadata.is_file() {
                    metadata.len()
                } else {
                    0
                },
                last_write_time_utc: modified(&metadata)?,
            },
        ));
    }
    entries.sort_by(|(left_name, left), (right_name, right)| match args.sort {
        Sort::Name => left_name.cmp(right_name),
        Sort::Size => right
            .size
            .cmp(&left.size)
            .then_with(|| left_name.cmp(right_name)),
        Sort::Date => right
            .last_write_time_utc
            .cmp(&left.last_write_time_utc)
            .then_with(|| left_name.cmp(right_name)),
    });
    json_result(
        entries
            .into_iter()
            .take(args.limit.clamp(1, 200) as usize)
            .map(|(_, item)| item)
            .collect::<Vec<_>>(),
    )
}

fn find(args: FindArgs) -> ToolResult {
    let mut folders = VecDeque::from([absolute(&args.root)?]);
    let modified_after = args
        .modified_after
        .map(|date| date.parse::<Timestamp>())
        .transpose()
        .map_err(error)?;
    let pattern: Vec<char> = args.pattern.to_lowercase().chars().collect();
    let mut matches = Vec::new();
    while let Some(folder) = folders.pop_front() {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(err) => return Err(error(err)),
        };
        for entry in entries {
            let entry = entry.map_err(error)?;
            let metadata = entry.metadata().map_err(error)?;
            if reparse(&metadata) {
                continue;
            }
            if metadata.is_dir() {
                folders.push_back(entry.path());
            } else if metadata.is_file()
                && metadata.len() >= args.minimum_size.max(0) as u64
                && matches_glob(
                    &pattern,
                    &entry.file_name().to_string_lossy().to_lowercase(),
                )
            {
                let last_write_time_utc = modified(&metadata)?;
                if modified_after.is_none_or(|time| last_write_time_utc >= time) {
                    matches.push(FileMatch {
                        full_name: entry.path(),
                        length: metadata.len(),
                        last_write_time_utc,
                    });
                    if matches.len() == 200 {
                        return json_result(matches);
                    }
                }
            }
        }
    }
    json_result(matches)
}

fn reparse(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn matches_glob(pattern: &[char], text: &str) -> bool {
    let text: Vec<_> = text.chars().collect();
    let (mut p, mut t, mut star, mut candidate) = (0, 0, None, 0);
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some(p);
                p += 1;
                candidate = t;
            }
            Some(c) if *c == '?' || *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ if star.is_some() => {
                p = star.unwrap() + 1;
                candidate += 1;
                t = candidate;
            }
            _ => return false,
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

fn modified(metadata: &Metadata) -> Result<Timestamp, String> {
    Timestamp::try_from(metadata.modified().map_err(error)?).map_err(error)
}

pub(crate) fn absolute(path: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(path).map_err(error)?;
    #[cfg(windows)]
    if path.components().any(|part| match part {
        std::path::Component::Prefix(prefix) => !matches!(
            prefix.kind(),
            std::path::Prefix::Disk(_)
                | std::path::Prefix::VerbatimDisk(_)
                | std::path::Prefix::UNC(_, _)
                | std::path::Prefix::VerbatimUNC(_, _)
        ),
        std::path::Component::Normal(name) => name.to_string_lossy().contains(':'),
        _ => false,
    }) {
        return Err("Alternate data streams and device paths are not supported.".into());
    }
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn credential_path(path: &Path) -> bool {
    const DENIED: &[&str] = &[
        ".ssh",
        ".aws",
        ".azure",
        ".kube",
        ".gnupg",
        "credentials",
        "vault",
        "protect",
        "passwords",
        "login data",
        "cookies",
        ".env",
        ".git-credentials",
        "auth.json",
        "credentials.json",
    ];
    path.iter().any(|part| {
        DENIED
            .iter()
            .any(|name| part.to_string_lossy().eq_ignore_ascii_case(name))
    }) || path.extension().is_some_and(|suffix| {
        ["pem", "pfx", "p12", "key", "kdbx"]
            .iter()
            .any(|name| suffix.to_string_lossy().eq_ignore_ascii_case(name))
    })
}

pub(crate) fn safe_open(path: &Path) -> Result<(PathBuf, File), String> {
    let path = absolute(path)?;
    let resolved = fs::canonicalize(&path).map_err(error)?;
    if credential_path(&path) || credential_path(&resolved) {
        return Err("Credential paths cannot be read.".into());
    }
    let file = File::open(&resolved).map_err(error)?;
    #[cfg(windows)]
    if credential_path(&crate::windows::file_path(&file)?) {
        return Err("Credential paths cannot be read.".into());
    }
    if !file.metadata().map_err(error)?.is_file() {
        return Err("Only regular files can be read.".into());
    }
    Ok((path, file))
}

fn read_text(path: &Path) -> ToolResult {
    const LIMIT: usize = 20 * 1024;
    let (_, mut file) = safe_open(path)?;
    let mut data = Vec::new();
    file.by_ref()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .map_err(error)?;
    let cut = data.len() > LIMIT;
    data.truncate(LIMIT);
    let text = if data.starts_with(&[255, 254]) || data.starts_with(&[254, 255]) {
        let little_endian = data[0] == 255;
        let pairs = &data[2..];
        if !cut && pairs.len() % 2 != 0 {
            return Err("Invalid UTF-16 text.".into());
        }
        let mut units: Vec<_> = pairs
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                if little_endian {
                    u16::from_le_bytes(*pair)
                } else {
                    u16::from_be_bytes(*pair)
                }
            })
            .collect();
        if cut
            && units
                .last()
                .is_some_and(|unit| (0xd800..=0xdbff).contains(unit))
        {
            units.pop();
        }
        String::from_utf16(&units).map_err(error)?
    } else {
        if data.contains(&0) {
            return Err("Only text files can be read.".into());
        }
        match std::str::from_utf8(&data) {
            Ok(text) => text.into(),
            Err(err) if cut && err.error_len().is_none() => {
                std::str::from_utf8(&data[..err.valid_up_to()])
                    .map_err(error)?
                    .into()
            }
            Err(err) => return Err(error(err)),
        }
    };
    let mut result = text.trim_start_matches('\u{feff}').to_owned();
    if cut {
        result.push_str("\n(cut at 20 KB)");
    }
    Ok(result)
}

fn comparable(path: &Path) -> Result<PathBuf, String> {
    let mut parent = path;
    let mut suffix = Vec::new();
    loop {
        match fs::canonicalize(parent) {
            Ok(mut base) => {
                for name in suffix.into_iter().rev() {
                    base.push(name);
                }
                #[cfg(windows)]
                {
                    return Ok(PathBuf::from(base.to_string_lossy().to_lowercase()));
                }
                #[cfg(not(windows))]
                {
                    return Ok(base);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                suffix.push(parent.file_name().ok_or_else(|| error(&err))?);
                parent = parent.parent().ok_or_else(|| error(&err))?;
            }
            Err(err) => return Err(error(err)),
        }
    }
}

pub(crate) fn writable(path: &Path, skills: Option<&Path>) -> Result<PathBuf, String> {
    let full = absolute(path)?;
    if let Some(skills) = skills {
        let folder = comparable(&absolute(skills)?)?;
        let target = comparable(&full)?;
        if folder.starts_with(&target) || target.starts_with(folder) {
            return Err("Tools cannot change the personal skills folder. Use the Skills dialog in WindowsAxon.".into());
        }
    }
    Ok(full)
}

fn copy(source: &Path, destination: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::windows::file_copy(source, destination)
    }
    #[cfg(not(windows))]
    {
        let mut input = File::open(source).map_err(error)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
            .map_err(error)?;
        if let Err(failure) = io::copy(&mut input, &mut output) {
            drop(output);
            let _ = fs::remove_file(destination);
            return Err(error(failure));
        }
        Ok(())
    }
}
