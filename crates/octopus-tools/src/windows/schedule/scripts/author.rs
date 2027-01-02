use super::{
    Language, ScheduledScripts, check_powershell_policy, powershell_program, python_program, save,
    valid_source,
};
use crate::{
    READ, ToolResult, definition, error, files::absolute, json_result, windows::undo::Journal,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use octopus_core::{
    agent::{Agent, AgentError},
    chat::{ChatClient, ToolDefinition},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command};
use uuid::Uuid;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const INSTRUCTIONS: &str = "+Write a complete Windows current-user script for the task. Return only JSON with Code, Summary, and Packages (an array of strings). +Use only the specified language version. Do not use tools, prompt for input, request elevation, change execution policy or security settings, +or write unbounded loops. Preserve existing files. Access the network only if requested. Keep writes inside the workspace unless a target is specified.";

#[derive(Deserialize, JsonSchema)]
struct CreateArgs {
    language: Language,
    task: String,
}

#[derive(Deserialize)]
struct Response {
    code: String,
    summary: String,
    #[serde(default)]
    packages: Vec<String>,
}

pub(crate) struct ScriptAuthor {
    definition: ToolDefinition,
    journal: Journal,
    drafts: ScheduledScripts,
}

impl ScriptAuthor {
    pub(in crate::windows) fn new(journal: Journal, drafts: ScheduledScripts) -> Self {
        Self {
            definition: definition::<CreateArgs>(
                "script_create",
                "Generate a PowerShell or Python script, check its syntax, and save it for review without running it. Use the returned Id with task_create.",
            ),
            journal,
            drafts,
        }
    }

    pub(crate) fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    pub(crate) fn register(self, agent: &mut Agent<'_>) -> Result<(), AgentError> {
        let model = agent.chat_client().clone();
        let author = Arc::new(self);
        agent.add_tool(
            author.definition.clone(),
            READ,
            Box::new(move |call| {
                let args = serde_json::from_value(Value::Object(call.arguments.clone()));
                let author = author.clone();
                let model = model.clone();
                Box::pin(async move {
                    let args = args.map_err(|error| format!("Invalid tool arguments: {error}"))?;
                    tokio::time::timeout(Duration::from_secs(300), author.create(&model, args))
                        .await
                        .map_err(|_| "Script creation timed out.".to_string())?
                })
            }),
        )
    }

    async fn create(&self, model: &ChatClient, args: CreateArgs) -> ToolResult {
        if args.task.trim().is_empty() {
            return Err("Provide the script task.".into());
        }
        let data = absolute(self.journal.data_folder()?)?;
        let workspace = data.join("work").join(self.journal.session());
        let (program, version) = match args.language {
            Language::PowerShell => {
                check_powershell_policy()?;
                (powershell_program()?, "Windows PowerShell 5.1".to_string())
            }
            Language::Python => {
                let python = python_program(&data)?;
                let version = command(&python, &["-I", "--version"], &[]).await?;
                (python, version.trim().to_owned())
            }
        };
        let prompt = format!(
            "Language: {}\nTarget: {version}\nWorkspace: {}\nTask: {}",
            args.language.name(),
            workspace.display(),
            args.task
        );
        let reply = model
            .complete_text(INSTRUCTIONS, &prompt, 16_384)
            .await
            .map_err(error)?;
        let draft = parse(&reply)?;
        validate(args.language, &program, &draft.code).await?;
        let id = Uuid::new_v4().simple().to_string();
        let path = workspace.join(format!("{id}.{}", args.language.extension()));
        let code = preview(&draft.code);
        save(&workspace, &path, draft.code.as_bytes())?;
        self.drafts
            .add(id.clone(), args.language, draft.code, Some(path.clone()))?;
        json_result(json!({
            "Id": id, "Summary": draft.summary, "Packages": draft.packages,
            "Code": code, "Path": path, "Executed": false
        }))
    }
}

fn parse(reply: &str) -> Result<Response, String> {
    let mut text = reply.trim();
    if text.starts_with("```") {
        let (_, body) = text
            .split_once('\n')
            .ok_or("Script writer returned invalid JSON.")?;
        text = body
            .strip_suffix("```")
            .ok_or("Script writer returned invalid JSON.")?
            .trim();
    }
    let fields: serde_json::Map<String, Value> =
        serde_json::from_str(text).map_err(|_| "Script writer returned invalid JSON.")?;
    let fields = fields
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    let reply: Response = serde_json::from_value(Value::Object(fields))
        .map_err(|_| "Script writer returned an invalid draft.")?;
    if !valid_source(&reply.code) {
        return Err("Script writer returned invalid code.".into());
    }
    Ok(reply)
}

fn preview(code: &str) -> String {
    let mut units = 0;
    for (index, ch) in code.char_indices() {
        if units + ch.len_utf16() > 2_000 {
            return format!(
                "{}\n... ({} more characters in Path)",
                &code[..index],
                code[index..].encode_utf16().count()
            );
        }
        units += ch.len_utf16();
    }
    code.into()
}

async fn validate(language: Language, program: &Path, code: &str) -> Result<(), String> {
    match language {
        Language::PowerShell => {
            const PARSER: &str = r#"
$ErrorActionPreference = 'Stop'
$source = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd()))
$tokens = $null
$errors = $null
[void][Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$errors)
if ($errors.Count -gt 0) {
    [Console]::Error.WriteLine($errors[0].Message)
    exit 1
}
"#;
            check_powershell_policy()?;
            let input = STANDARD.encode(code);
            command(
                program,
                &["-NoProfile", "-NonInteractive", "-Command", PARSER],
                input.as_bytes(),
            )
            .await?;
        }
        Language::Python => {
            const PARSER: &str = "import sys; compile(sys.stdin.buffer.read(), '<draft>', 'exec')";
            command(program, &["-I", "-c", PARSER], code.as_bytes()).await?;
        }
    }
    Ok(())
}

async fn command(program: &Path, args: &[&str], input: &[u8]) -> ToolResult {
    let mut child = Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(error)?;
    let output = tokio::time::timeout(Duration::from_secs(30), async {
        let mut stdin = child.stdin.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
        let sent = stdin.write_all(input).await;
        drop(stdin);
        let output = child.wait_with_output().await?;
        if output.status.success() {
            sent?;
        }
        Ok::<_, std::io::Error>(output)
    })
    .await
    .map_err(|_| "The script syntax check timed out.".to_string())?
    .map_err(error)?;
    if !output.status.success() {
        let detail: String = String::from_utf8_lossy(&output.stderr)
            .trim()
            .chars()
            .take(800)
            .collect();
        return Err(format!(
            "{} failed with {}. {detail}",
            program.file_name().unwrap_or_default().to_string_lossy(),
            output.status
        ));
    }
    let text = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    Ok(String::from_utf8_lossy(text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn fenced_draft_retains_full_code_and_bounds_the_preview() {
        let source = format!("{}\nexit 0", "測".repeat(2001));
        let reply = format!(
            "```json\n{}\n```",
            json!({"CODE":source,"Summary":"Draft","Packages":[]})
        );
        let draft = parse(&reply).unwrap();
        assert_eq!(draft.code, source);
        assert!(preview(&draft.code).ends_with("(8 more characters in Path)"));
        assert!(parse(r#"{"Code":" ","Summary":"Missing code"}"#).is_err());
    }

    #[tokio::test]
    async fn native_parsers_reject_invalid_scripts() {
        let powershell = powershell_program().unwrap();
        assert!(
            validate(Language::PowerShell, &powershell, "if (")
                .await
                .is_err()
        );
        if let Some(python) = std::env::var_os("AXON_TEST_PYTHON").map(PathBuf::from) {
            assert!(validate(Language::Python, &python, "def (").await.is_err());
        }
    }
}
