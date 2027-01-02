use super::{
    current,
    tests::{Fixture, TASK_TESTS},
};
use crate::{ToolSet, ToolSettings};
use jiff::{SignedDuration, Timestamp, tz::TimeZone};
use octopus_core::{
    agent::{Agent, ApprovalAnswer, ApprovalPrompter},
    approval::{Decision, ToolCall},
    chat::ChatClient,
    settings::{ApprovalLevel, Settings},
};
use serde_json::{Value, json};
use std::{
    future::Future,
    io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

#[tokio::test]
async fn powershell_draft_is_approved_run_and_restored_by_task_scheduler() {
    exercise("powershell", None).await;
}

#[tokio::test]
async fn python_draft_is_approved_run_and_restored_by_task_scheduler() {
    let Some(python) = std::env::var_os("AXON_TEST_PYTHON").map(PathBuf::from) else {
        eprintln!(
            "Set AXON_TEST_PYTHON to a local CPython executable for the native Python scheduling test."
        );
        return;
    };
    exercise("python", Some(python)).await;
}

async fn exercise(language: &'static str, python: Option<PathBuf>) {
    let _guard = TASK_TESTS.lock().await;
    let data = tempfile::tempdir().unwrap();
    let fixture = Fixture::new();
    if let Some(python) = python {
        let output = std::process::Command::new(python)
            .args(["-I", "-m", "venv", "--without-pip"])
            .arg(data.path().join(r"python\.venv"))
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let marker = data.path().join("scheduled marker.txt");
    let padding = "# Full review fixture\n".repeat(110);
    let code = if language == "powershell" {
        let target = marker.to_string_lossy().replace('\'', "''");
        format!("{padding}[IO.File]::AppendAllText('{target}', '{language}')")
    } else {
        let target = serde_json::to_string(&marker.to_string_lossy()).unwrap();
        format!(
            "{padding}with open({target}, 'a', encoding='utf-8') as marker:\n    marker.write('{language}')\n"
        )
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let settings = Settings::load(
        &json!({"Models":{
            "Endpoints":{"local":{"BaseUrl":url,"Api":"ChatCompletions"}},
            "Chat":{"Model":"fixture","StepMode":"Native"}
        }})
        .to_string(),
    )
    .unwrap();
    let client = ChatClient::connect(&settings.models, &|_: &str| {
        Err(io::ErrorKind::NotFound.into())
    })
    .await
    .unwrap();
    let set = ToolSet::new(ToolSettings {
        data_folder: Some(data.path().into()),
        ..ToolSettings::default()
    });
    let mut agent = Agent::new(&client, ApprovalLevel::Read);
    set.register(&mut agent).unwrap();
    let task = tokio::spawn(model(
        listener,
        language,
        code.clone(),
        marker.clone(),
        fixture.name.clone(),
    ));
    let mut prompt = Prompt {
        code: &code,
        marker: &marker,
        created: 0,
        approvals: Vec::new(),
    };

    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(45),
            agent.run("Schedule the fixture", 10, &mut prompt, |_| {})
        )
        .await
        .unwrap()
        .unwrap(),
        "Finished"
    );
    let path = task.await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        language.repeat(2)
    );
    assert!(current(&path).unwrap().is_some());
    assert_eq!(
        prompt.approvals,
        [
            "task_create",
            "task_create",
            "task_run",
            "task_delete",
            "undo_last",
            "task_run"
        ]
    );
}

struct Prompt<'a> {
    code: &'a str,
    marker: &'a Path,
    created: usize,
    approvals: Vec<String>,
}

impl ApprovalPrompter for Prompt<'_> {
    fn ask<'a>(
        &'a mut self,
        call: &'a ToolCall,
        decision: &'a Decision,
    ) -> Pin<Box<dyn Future<Output = ApprovalAnswer> + Send + 'a>> {
        self.approvals.push(call.name.clone());
        assert!(!decision.allow_for_conversation);
        let answer = if call.name == "task_create" {
            assert!(!self.marker.exists());
            assert!(decision.note.as_deref().unwrap().contains(self.code));
            self.created += 1;
            if self.created == 1 {
                ApprovalAnswer::Deny
            } else {
                ApprovalAnswer::Allow
            }
        } else {
            ApprovalAnswer::Allow
        };
        Box::pin(async move { answer })
    }
}

async fn model(
    listener: TcpListener,
    language: &str,
    code: String,
    marker: PathBuf,
    name: String,
) -> String {
    let start = (Timestamp::now() + SignedDuration::from_hours(2))
        .to_zoned(TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let mut create_args = Value::Null;
    let mut path = String::new();
    for step in 0..10 {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"].as_str().unwrap();
        let response = match step {
            0 => {
                assert!(
                    request["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["function"]["name"] == "script_create")
                );
                tool(
                    step,
                    "script_create",
                    json!({"language":language, "task":"Append to the fixture marker"}),
                )
            }
            1 => {
                assert!(!request.as_object().unwrap().contains_key("tools"));
                assert_eq!(request["max_completion_tokens"], 16_384);
                assert_eq!(messages.len(), 2);
                assert!(last.contains(&format!("Language: {language}")));
                assert!(last.contains("Append to the fixture marker"));
                answer(
                    &json!({"Code":code, "Summary":"Append one fixture marker", "Packages":[]})
                        .to_string(),
                )
            }
            2 => {
                let draft: Value = serde_json::from_str(last).unwrap();
                assert_eq!(draft["Executed"], false);
                assert_eq!(draft["Packages"], json!([]));
                assert_eq!(
                    std::fs::read_to_string(draft["Path"].as_str().unwrap()).unwrap(),
                    code
                );
                assert!(
                    draft["Code"]
                        .as_str()
                        .unwrap()
                        .contains("more characters in Path")
                );
                assert!(!marker.exists());
                create_args =
                    json!({"name":name, "schedule":"once", "start":start, "scriptId":draft["Id"]});
                tool(step, "task_create", create_args.clone())
            }
            3 => {
                assert_eq!(last, "The user denied the tool call.");
                for candidate in [
                    format!(r"\WindowsAxon\{name}"),
                    format!(r"\WindowsAxon - {name}"),
                ] {
                    assert!(current(&candidate).unwrap().is_none());
                }
                tool(step, "task_create", create_args.clone())
            }
            4 => {
                let status: Value = serde_json::from_str(last).unwrap();
                path = status["Path"].as_str().unwrap().into();
                assert_eq!(status["Enabled"], true);
                assert!(!marker.exists());
                tool(step, "task_run", json!({"path":path}))
            }
            5 => {
                assert_eq!(last, format!("Requested a run of scheduled task {path}."));
                wait_for_marker(&marker, language).await;
                tool(step, "task_delete", json!({"path":path}))
            }
            6 => {
                assert_eq!(last, format!("Deleted scheduled task {path}."));
                assert!(current(&path).unwrap().is_none());
                tool(step, "undo_last", json!({}))
            }
            7 => {
                assert!(last.starts_with(&format!("Restored {path} to ")), "{last}");
                tool(step, "task_get", json!({"path":path}))
            }
            8 => {
                let restored: Value = serde_json::from_str(last).unwrap();
                assert_eq!(restored["Status"]["Enabled"], true);
                tool(step, "task_run", json!({"path":path}))
            }
            _ => {
                assert_eq!(last, format!("Requested a run of scheduled task {path}."));
                wait_for_marker(&marker, &language.repeat(2)).await;
                answer("Finished")
            }
        };
        let body = format!("data: {response}\r\n\r\ndata: [DONE]\r\n\r\n");
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }
    path
}

async fn read_request(stream: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some((header, value)) = line.split_once(':')
            && header.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn tool(step: usize, name: &str, args: Value) -> Value {
    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call{step}"),"type":"function",
        "function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
}

fn answer(text: &str) -> Value {
    json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})
}

async fn wait_for_marker(path: &Path, expected: &str) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while std::fs::read_to_string(path).as_deref().ok() != Some(expected) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Task Scheduler did not produce the fixture marker");
}
