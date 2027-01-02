use crate::{
    DANGER, NoArgs, ToolResult, ToolRisk, ToolSet, error,
    windows::{execution, registry::value_at, settings::windows_path, undo::Journal},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::process::Command;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

mod author;
pub(crate) use author::ScriptAuthor;

#[derive(Clone, Default)]
pub struct ScheduledScripts {
    drafts: Arc<Mutex<HashMap<String, Arc<Draft>>>>,
}

struct Draft {
    language: Language,
    code: String,
    path: Option<PathBuf>,
}

#[derive(Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Language {
    PowerShell,
    Python,
}

const POLICY: &str = r"Software\Policies\Microsoft\Windows\PowerShell";
const MAX_SCRIPT_UNITS: usize = 100_000;
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
const PYTHON_TIMEOUT: Duration = Duration::from_secs(300);
static PYTHON_MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Deserialize, JsonSchema)]
struct Run {
    id: String,
    #[serde(default)]
    elevated: bool,
}

#[derive(Deserialize, JsonSchema)]
struct Package {
    name: String,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal, scripts: ScheduledScripts) {
    let approvals = ToolRisk {
        policy_driven: true,
        ..DANGER
    };
    let runner = journal.clone();
    set.add("script_run", "Run a previously created script after approval. Verifies the complete draft before executing it.",
        approvals, move |args: Run| {
            let (journal, scripts) = (runner.clone(), scripts.clone());
            async move { run_script(&scripts, &journal, args).await }
        });
    let setup = journal.clone();
    set.add("python_ensure", "Prepare an isolated Python 3.11+ environment. May install Python with winget for this user.",
        approvals, move |_: NoArgs| {
            let journal = setup.clone();
            async move { ensure_python(journal.data_folder()?).await }
        });
    set.add(
        "python_install_package",
        "Install a named package in the isolated Python environment.",
        approvals,
        move |args: Package| {
            let journal = journal.clone();
            async move {
                let name = args.name.trim();
                if !regex::Regex::new(
                    r"^[A-Za-z0-9][A-Za-z0-9._-]{0,100}(==[A-Za-z0-9][A-Za-z0-9._-]{0,50})?$",
                )
                .expect("valid package pattern")
                .is_match(name)
                {
                    return Err("Use a package name, optionally with ==version.".into());
                }
                let _guard = PYTHON_MUTATION.lock().await;
                let mut command = Command::new(python_program(journal.data_folder()?)?);
                command.args([
                    "-I",
                    "-m",
                    "pip",
                    "--isolated",
                    "install",
                    "--disable-pip-version-check",
                    "--no-input",
                    name,
                ]);
                execution::checked(command, PYTHON_TIMEOUT).await
            }
        },
    );
}

async fn run_script(scripts: &ScheduledScripts, journal: &Journal, request: Run) -> ToolResult {
    let draft = scripts.verified(&request.id)?;
    let path = draft
        .path
        .as_ref()
        .ok_or("The draft has no reviewed workspace file.")?;
    let workspace = path.parent().ok_or("The script workspace is missing.")?;
    let data = journal.data_folder()?;
    let result = if request.elevated {
        if matches!(draft.language, Language::PowerShell) {
            check_powershell_policy()?;
        }
        let hash = format!("{:x}", Sha256::digest(draft.code.as_bytes()));
        crate::windows::elevated::launch(path, &hash, SCRIPT_TIMEOUT).await
    } else {
        let (mut command, input) = match draft.language {
            Language::PowerShell => {
                check_powershell_policy()?;
                let mut command = Command::new(powershell_program()?);
                command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "-"]);
                let approved = STANDARD.encode(draft.code.as_bytes());
                let input = format!(
                    "[Console]::OutputEncoding = [Text.UTF8Encoding]::new()\n$ErrorActionPreference='Stop'\ntry {{ & ([scriptblock]::Create([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{approved}')))) }} catch {{ [Console]::Error.WriteLine($_); exit 1 }}\n\n"
                );
                (command, input)
            }
            Language::Python => {
                let mut command = Command::new(python_program(data)?);
                command.args(["-I", "-X", "utf8", "-"]);
                (command, draft.code.clone())
            }
        };
        command.current_dir(workspace);
        execution::run(command, Some(input.as_bytes()), SCRIPT_TIMEOUT, true).await
    };
    let output_path = path.with_extension("out.txt");
    let (status, output) = match result {
        Ok(result) => (
            result.exit_code,
            format!("{}{}", result.stdout, result.stderr),
        ),
        Err(text) => (-1, text),
    };
    let mut file = tempfile::NamedTempFile::new_in(workspace).map_err(error)?;
    file.write_all(output.as_bytes()).map_err(error)?;
    file.persist(&output_path).map_err(error)?;
    let preview: String = output.chars().take(8000).collect();
    let message = format!(
        "Exit code {status}. Output file: {}\n{preview}",
        output_path.display()
    );
    if status == 0 {
        Ok(message)
    } else {
        Err(message)
    }
}

async fn find_python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut folders: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|folder| folder.is_absolute())
        .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let root = PathBuf::from(local).join(r"Programs\Python");
        folders.push(root.join("Launcher"));
        if let Ok(children) = fs::read_dir(&root) {
            folders.extend(children.filter_map(Result::ok).map(|child| child.path()));
        }
    }
    let probe = "import sys; print(sys.executable if sys.version_info >= (3, 11) else '')";
    for folder in folders {
        if folder
            .to_string_lossy()
            .to_lowercase()
            .contains(r"\microsoft\windowsapps")
        {
            continue;
        }
        for name in ["py.exe", "python.exe"] {
            let file = folder.join(name);
            if !file.is_file() {
                continue;
            }
            let mut command = Command::new(&file);
            if name == "py.exe" {
                command.arg("-3");
            }
            if let Ok(path) = execution::checked(
                {
                    command.args(["-I", "-c", probe]);
                    command
                },
                Duration::from_secs(5),
            )
            .await
            {
                let path = PathBuf::from(path.trim());
                if path.is_absolute() && path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}

async fn ensure_python(data: &Path) -> ToolResult {
    let _guard = PYTHON_MUTATION.lock().await;
    if let Ok(file) = python_program(data) {
        let mut command = Command::new(file);
        command.args(["-I", "--version"]);
        return execution::checked(command, Duration::from_secs(15)).await;
    }
    let python = if let Some(python) = find_python().await {
        python
    } else {
        execution::install("Python.Python.3.14").await?;
        find_python()
            .await
            .ok_or("Python 3.11 or later could not be found.")?
    };
    let root = crate::files::absolute(data)?.join(r"python\.venv");
    let mut command = Command::new(python);
    command.args(["-I", "-m", "venv"]).arg(&root);
    execution::checked(command, PYTHON_TIMEOUT).await?;
    let mut command = Command::new(python_program(data)?);
    command.args(["-I", "--version"]);
    execution::checked(command, Duration::from_secs(15)).await
}

impl Language {
    fn name(self) -> &'static str {
        match self {
            Self::PowerShell => "powershell",
            Self::Python => "python",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::PowerShell => "ps1",
            Self::Python => "py",
        }
    }
}

impl ScheduledScripts {
    /// Makes an immutable script draft available for review and scheduling in this agent.
    pub fn insert(&self, id: String, language: &str, source: String) -> Result<(), String> {
        let language = match language {
            "powershell" => Language::PowerShell,
            "python" => Language::Python,
            _ => return Err("language must be powershell or python.".into()),
        };
        self.add(id, language, source, None)
    }

    fn add(
        &self,
        id: String,
        language: Language,
        source: String,
        path: Option<PathBuf>,
    ) -> Result<(), String> {
        if id.is_empty() || !valid_source(&source) {
            return Err("The script draft is invalid.".into());
        }
        let mut drafts = self.drafts.lock().map_err(error)?;
        let Entry::Vacant(entry) = drafts.entry(id) else {
            return Err("A script with that ID already exists.".into());
        };
        entry.insert(Arc::new(Draft {
            language,
            code: source,
            path,
        }));
        Ok(())
    }

    fn verified(&self, id: &str) -> Result<Arc<Draft>, String> {
        let draft = self
            .drafts
            .lock()
            .map_err(error)?
            .get(id)
            .cloned()
            .ok_or("The script draft could not be verified. Use script_create first.")?;
        if let Some(path) = &draft.path {
            use std::io::Read;
            let file = fs::File::open(path).map_err(error)?;
            let mut bytes = Vec::new();
            file.take(draft.code.len() as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(error)?;
            if bytes != draft.code.as_bytes() {
                return Err("The script changed after creation or approval. Create and approve a new script.".into());
            }
        }
        Ok(draft)
    }

    pub(super) fn review(&self, id: &str) -> Option<String> {
        let draft = self.verified(id).ok()?;
        let language = draft.language.name();
        Some(format!(
            "Review the complete {language} script:\n{}",
            draft.code
        ))
    }

    pub(super) fn prepare(
        &self,
        id: &str,
        name: &str,
        data: &Path,
    ) -> Result<(PathBuf, String, PathBuf), String> {
        let draft = self.verified(id)?;
        let folder = crate::files::absolute(data)?.join("scheduled");
        let (program, bytes) = match draft.language {
            Language::PowerShell => {
                check_powershell_policy()?;
                let mut bytes = Vec::new();
                if !draft.code.starts_with('\u{feff}') {
                    bytes.extend_from_slice(b"\xef\xbb\xbf");
                }
                bytes.extend_from_slice(draft.code.as_bytes());
                (powershell_program()?, bytes)
            }
            Language::Python => {
                let python = python_program(data)?.with_file_name("pythonw.exe");
                if !python.is_file() {
                    return Err(
                        "WindowsAxon's Python virtual environment is missing pythonw.exe.".into(),
                    );
                }
                (python, draft.code.as_bytes().to_vec())
            }
        };
        let hash = format!("{:X}", Sha256::digest(&bytes));
        let extension = draft.language.extension();
        let path = folder.join(format!("{name}-{}.{extension}", &hash[..8]));
        save(&folder, &path, &bytes)?;
        let path = path
            .to_str()
            .ok_or("The scheduled script path is not Unicode.")?;
        let arguments = match draft.language {
            Language::PowerShell => powershell(path, &hash),
            Language::Python => python(path, &hash),
        };
        Ok((program, arguments, folder))
    }
}

fn valid_source(source: &str) -> bool {
    !source.trim().is_empty()
        && !source.contains('\0')
        && source.encode_utf16().take(MAX_SCRIPT_UNITS + 1).count() <= MAX_SCRIPT_UNITS
}

pub(in crate::windows) fn check_powershell_policy() -> Result<(), String> {
    for root in ["HKLM", "HKCU"] {
        let path = format!("{root}\\{POLICY}");
        if !value_at(&path, "ExecutionPolicy")?.is_null()
            || !value_at(&path, "EnableScripts")?.is_null()
        {
            return Err("An administrator PowerShell policy is configured. WindowsAxon will not run PowerShell scripts.".into());
        }
    }
    Ok(())
}

pub(in crate::windows) fn powershell_program() -> Result<PathBuf, String> {
    let system = windows_path(|buffer| unsafe { GetSystemDirectoryW(Some(buffer)) })?;
    Ok(system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
}

fn python_program(data: &Path) -> Result<PathBuf, String> {
    let path = crate::files::absolute(data)?.join(r"python\.venv\Scripts\python.exe");
    if !path.is_file() {
        return Err("Run python_ensure before creating or scheduling Python scripts.".into());
    }
    Ok(path)
}
fn save(folder: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(folder).map_err(error)?;
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(bytes).map_err(error)?;
            file.sync_data().map_err(error)
        }
        Err(failure) if failure.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs::metadata(path).map_err(error)?.len() != bytes.len() as u64
                || fs::read(path).map_err(error)? != bytes
            {
                return Err(
                    "The scheduled script copy was modified. Choose a different task name.".into(),
                );
            }
            Ok(())
        }
        Err(failure) => Err(error(failure)),
    }
}

fn powershell(path: &str, hash: &str) -> String {
    let path = path.replace('\'', "''");
    format!(
        r#"-NoProfile -NonInteractive -Command "$ErrorActionPreference = 'Stop'
foreach ($root in 'LocalMachine','CurrentUser') {{
    $key = [Microsoft.Win32.Registry]::$root.OpenSubKey('{POLICY}')
    if ($null -ne $key) {{
        try {{
            if ($null -ne $key.GetValue('ExecutionPolicy') -or $null -ne $key.GetValue('EnableScripts')) {{
                exit 358913
            }}
        }} finally {{ $key.Dispose() }}
    }}
}}
$path = '{path}'
$file = [IO.File]::Open($path, 'Open', 'Read', 'Read')
try {{
    $sha = [Security.Cryptography.SHA256]::Create()
    try {{
        $actual = [BitConverter]::ToString($sha.ComputeHash($file)).Replace('-', '')
    }} finally {{ $sha.Dispose() }}
    if ($actual -ne '{hash}') {{
        throw 'The approved script was modified.'
    }}
    & $path
    if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}
}} finally {{ $file.Dispose() }}""#
    )
}

fn python(path: &str, hash: &str) -> String {
    const LAUNCHER: &str = r#"import hashlib
import pathlib
import sys
import types

path, expected = sys.argv[1:]
source = pathlib.Path(path).read_bytes()
if hashlib.sha256(source).hexdigest() != expected.lower():
    sys.exit('The approved script was modified.')

sys.argv[:] = [path]
main = types.ModuleType('__main__')
main.__file__ = path
main.__cached__ = None
sys.modules['__main__'] = main
exec(compile(source, path, 'exec'), main.__dict__)"#;
    format!("-I -X utf8 -c \"{LAUNCHER}\" \"{path}\" {hash}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolSet, ToolSettings, tests::invoke};
    use octopus_core::{
        approval::{ApprovalPolicy, Outcome, ToolCall},
        settings::ApprovalLevel,
    };
    use serde_json::json;
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    #[tokio::test]
    async fn script_run_executes_only_the_verified_draft() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("fixture.ps1");
        let source = "Write-Output 'verified script output'";
        fs::write(&path, source).unwrap();
        let set = ToolSet::new(ToolSettings {
            data_folder: Some(folder.path().into()),
            ..ToolSettings::default()
        });
        set.scheduled_scripts()
            .add(
                "direct".into(),
                Language::PowerShell,
                source.into(),
                Some(path.clone()),
            )
            .unwrap();
        let args = json!({"id": "direct"});
        let output = invoke(&set, "script_run", args.clone()).await.unwrap();
        assert!(output.contains("verified script output"));
        assert!(
            fs::read_to_string(path.with_extension("out.txt"))
                .unwrap()
                .contains("verified script output")
        );
        fs::write(path, "Write-Output 'unapproved'").unwrap();
        assert!(
            invoke(&set, "script_run", args)
                .await
                .unwrap_err()
                .contains("script changed")
        );
    }

    #[test]
    fn editing_a_saved_draft_invalidates_review_and_scheduling() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("draft.ps1");
        let source = "Write-Output 'original'";
        save(folder.path(), &path, source.as_bytes()).unwrap();
        let drafts = ScheduledScripts::default();
        drafts
            .add(
                "draft".into(),
                Language::PowerShell,
                source.into(),
                Some(path.clone()),
            )
            .unwrap();
        assert!(drafts.review("draft").unwrap().contains(source));
        fs::write(&path, "Write-Output 'modified'").unwrap();
        assert!(drafts.review("draft").is_none());
        assert_eq!(
            drafts
                .prepare("draft", "Test Draft", folder.path())
                .unwrap_err(),
            "The script changed after creation or approval. Create and approve a new script."
        );
        assert!(!folder.path().join("scheduled").exists());
    }

    #[tokio::test]
    async fn scheduled_draft_is_shown_in_full_and_the_launcher_checks_its_bytes() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join("script-ran.txt");
        let marker_literal = marker.to_string_lossy().replace('\'', "''");
        let code = format!("[IO.File]::WriteAllText('{marker_literal}', 'test fixture')");
        let set = ToolSet::new(ToolSettings {
            data_folder: Some(folder.path().into()),
            ..ToolSettings::default()
        });
        let drafts = set.scheduled_scripts();
        drafts
            .insert("fixture".into(), "powershell", code.clone())
            .unwrap();
        assert!(
            drafts
                .insert("fixture".into(), "powershell", "exit 0".into())
                .is_err()
        );
        let mut policy = ApprovalPolicy::new(ApprovalLevel::Local, None);
        set.configure_approval(&mut policy);
        let args = json!({"name":"Script Fixture","schedule":"logon","scriptId":"fixture"});
        let call = ToolCall {
            id: "test".into(),
            name: "task_create".into(),
            arguments: args.as_object().unwrap().clone(),
        };
        let decision = policy.decide(&call);
        assert_eq!(decision.outcome, Outcome::Ask);
        assert!(decision.note.unwrap().contains(&code));
        assert!(
            invoke(
                &set,
                "task_create",
                json!({"name":"Unknown Draft Fixture","schedule":"logon","scriptId":"absent"})
            )
            .await
            .unwrap_err()
            .contains("The script draft could not be verified.")
        );

        let (program, arguments, staged) = drafts
            .prepare("fixture", "Script Fixture", folder.path())
            .unwrap();
        let launch = || {
            std::process::Command::new(&program)
                .raw_arg(&arguments)
                .creation_flags(CREATE_NO_WINDOW.0)
                .output()
                .unwrap()
        };
        let result = launch();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read_to_string(&marker).unwrap(), "test fixture");
        let saved = fs::read_dir(staged)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(
            saved,
            format!("[IO.File]::WriteAllText('{marker_literal}', 'changed')"),
        )
        .unwrap();
        let result = launch();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("The approved script was modified.")
        );
        assert_eq!(fs::read_to_string(&marker).unwrap(), "test fixture");
    }
}
