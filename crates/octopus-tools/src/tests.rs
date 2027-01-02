use super::*;
use octopus_core::{
    approval::{Outcome, ToolCall},
    settings::ApprovalLevel,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Write,
    path::Path,
};

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.into(),
        id: "test".into(),
        arguments: args.as_object().unwrap().clone(),
    }
}

pub(crate) async fn invoke(set: &ToolSet, name: &str, args: Value) -> ToolResult {
    invoke_output(set, name, args)
        .await
        .map(|output| output.text)
}

async fn invoke_output(set: &ToolSet, name: &str, args: Value) -> Result<ToolOutput, String> {
    let tool = set
        .tools
        .iter()
        .find(|tool| tool.definition.name == name)
        .unwrap();
    (tool.handler)(&call(name, args)).await
}

async fn result(set: &ToolSet, name: &str, args: Value) -> String {
    invoke(set, name, args)
        .await
        .unwrap_or_else(|failure| panic!("{name}: {failure}"))
}

fn value(text: String) -> Value {
    serde_json::from_str(&text).unwrap()
}

#[test]
fn installed_tools_have_the_expected_local_and_remote_approval() {
    let set = ToolSet::new(ToolSettings::default());
    let definitions: BTreeSet<_> = set
        .definitions()
        .map(|(tool, _)| tool.name.as_str())
        .collect();
    let mut checked = BTreeSet::new();
    let groups: &[(&[&str], [bool; 3], [bool; 3])] = &[
        (
            &[
                "calc_evaluate",
                "fs_list_dir",
                "fs_find_files",
                "net_dns_lookup",
            ],
            [false, true, true],
            [false, true, true],
        ),
        (
            &["fs_create_dir", "fs_copy"],
            [false, false, true],
            [false, false, true],
        ),
        (&["fs_read_text"], [true, true, true], [false, false, true]),
        #[cfg(windows)]
        (
            &["browser_snapshot", "browser_find", "browser_read"],
            [true, true, true],
            [false, false, true],
        ),
        #[cfg(windows)]
        (
            &[
                "browser_open",
                "browser_scroll",
                "browser_back",
                "browser_tabs",
                "browser_tab_select",
                "browser_close",
            ],
            [false, true, true],
            [false, true, true],
        ),
        #[cfg(windows)]
        (
            &["browser_type"],
            [false, false, true],
            [false, false, true],
        ),
        #[cfg(windows)]
        (
            &["browser_click", "browser_press", "web_read", "web_search"],
            [false, false, false],
            [false, false, false],
        ),
        (
            &[
                "fs_read_document",
                "fs_read_document_outline",
                "fs_search_document",
            ],
            [true, true, true],
            [false, false, false],
        ),
        (
            &["net_test_port"],
            [false, false, false],
            [false, false, false],
        ),
        #[cfg(windows)]
        (
            &[
                "clipboard_set",
                "fs_move",
                "ui_focus_window",
                "task_run",
                "task_set_enabled",
                "undo_last",
                "wallpaper_set",
                "theme_set_mode",
                "theme_apply",
                "volume_set",
                "brightness_set",
                "power_plan_set",
                "printer_set_default",
            ],
            [false, false, true],
            [false, false, true],
        ),
        #[cfg(windows)]
        (
            &["clipboard_get", "fs_delete", "task_create", "task_delete"],
            [false, false, false],
            [false, false, false],
        ),
        #[cfg(windows)]
        (
            &[
                "disk_get_usage",
                "system_get_info",
                "system_get_performance",
                "process_list",
                "service_list",
                "volume_get",
                "ui_list_windows",
                "registry_read",
                "net_get_config",
                "net_ping",
                "printer_list",
                "print_queue_list",
                "acl_get",
                "wallpaper_get",
                "theme_get",
                "theme_list",
                "power_plan_list",
                "task_list",
                "task_get",
                "task_history",
                "undo_list",
                "script_create",
            ],
            [false, true, true],
            [false, true, true],
        ),
        #[cfg(windows)]
        (
            &[
                "ui_snapshot",
                "ui_read_text",
                "ui_screenshot",
                "terminal_read",
            ],
            [true, true, true],
            [false, false, true],
        ),
        #[cfg(windows)]
        (
            &[
                "app_find",
                "app_list",
                "app_refresh_index",
                "winget_search",
                "eventlog_list_logs",
                "eventlog_query",
                "windows_update_search",
                "windows_update_history",
            ],
            [false, true, true],
            [false, true, true],
        ),
        #[cfg(windows)]
        (
            &[
                "settings_open",
                "control_panel_open",
                "admin_tool_open",
                "app_launch",
                "ui_type",
                "print_job_cancel",
                "printer_print_test_page",
            ],
            [false, false, true],
            [false, false, true],
        ),
        #[cfg(windows)]
        (
            &[
                "acl_set",
                "command_run",
                "process_stop",
                "registry_set_value",
                "registry_delete_value",
                "ui_click",
                "ui_close_window",
                "ui_drag",
                "ui_press_keys",
                "paint_new_canvas",
                "paint_draw_shape",
                "paint_draw_free",
                "paint_add_text",
                "paint_save",
                "script_run",
                "python_ensure",
                "python_install_package",
            ],
            [false, false, false],
            [false, false, false],
        ),
    ];
    for (names, local, remote) in groups {
        for (endpoint, expected) in [(None, local), (Some("remote.example"), remote)] {
            for (level, auto) in [
                ApprovalLevel::Ask,
                ApprovalLevel::Read,
                ApprovalLevel::Local,
                ApprovalLevel::All,
            ]
            .into_iter()
            .zip(expected.iter().copied().chain([true]))
            {
                let mut policy = ApprovalPolicy::new(level, endpoint.map(str::to_owned));
                set.configure_approval(&mut policy);
                for &name in *names {
                    checked.insert(name);
                    let call = call(name, json!({"path": "sample"}));
                    let decision = policy.decide(&call);
                    assert_eq!(
                        decision.outcome == Outcome::AutoApprove,
                        auto,
                        "{name} {level:?} {endpoint:?}"
                    );
                    if !auto {
                        assert!(!decision.allow_for_conversation, "{name}");
                        if matches!(
                            name,
                            "clipboard_get" | "net_test_port" | "task_create" | "task_delete"
                        ) {
                            assert!(decision.note.is_some(), "{name}");
                        }
                        policy.allow_for_conversation(&call);
                        assert_eq!(policy.decide(&call).outcome, Outcome::Ask, "{name}");
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let mut all = ApprovalPolicy::new(ApprovalLevel::All, None);
        set.configure_approval(&mut all);
        for name in ["winget_install", "windows_update_install"] {
            checked.insert(name);
            assert_eq!(all.decide(&call(name, json!({}))).outcome, Outcome::Ask);
        }
        assert_eq!(
            all.decide(&call("script_run", json!({"elevated":true})))
                .outcome,
            Outcome::Ask
        );
    }
    assert_eq!(checked, definitions);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_tool_mutations_are_scoped_and_undoable() {
    let profile = tempfile::tempdir().unwrap();
    let set = ToolSet::new(ToolSettings {
        data_folder: Some(profile.path().into()),
        ..ToolSettings::default()
    });
    let child = value(
        result(
            &set,
            "command_run",
            json!({"command": "echo axon-command-fixture",
        "workingDirectory": profile.path()}),
        )
        .await,
    );
    assert_eq!(child["exitCode"], 0);
    assert_eq!(
        child["stdout"].as_str().unwrap().trim(),
        "axon-command-fixture"
    );
    assert!(
        result(&set, "terminal_read", json!({"lines": 5}))
            .await
            .contains("axon-command-fixture")
    );

    let key = format!(
        r"HKCU\Software\WindowsAxonTests\{}",
        uuid::Uuid::new_v4().simple()
    );
    let args = json!({"path": key, "name": "value"});
    result(
        &set,
        "registry_set_value",
        json!({"path": key, "name": "value", "type": "REG_DWORD", "value": 42}),
    )
    .await;
    assert_eq!(
        value(result(&set, "registry_read", args.clone()).await)["Value"],
        42
    );
    result(&set, "registry_delete_value", args.clone()).await;
    assert!(value(result(&set, "registry_read", args.clone()).await).is_null());
    result(&set, "undo_last", json!({})).await;
    assert_eq!(
        value(result(&set, "registry_read", args).await)["Value"],
        42
    );
    assert!(invoke(&set, "registry_set_value", json!({"path": r"HKCU\Software\Policies", "name": "value", "type": "REG_DWORD", "value": 42})).await.is_err());
    let path = ::windows::core::HSTRING::from(key.strip_prefix("HKCU\\").unwrap());
    unsafe {
        ::windows::Win32::System::Registry::RegDeleteKeyW(
            ::windows::Win32::System::Registry::HKEY_CURRENT_USER,
            &path,
        )
    }
    .ok()
    .unwrap();

    let file = profile.path().join("test-acl.txt");
    fs::write(&file, "ACL fixture").unwrap();
    // Hosted runners can put TEMP behind a junction. Test ACL changes on the local path.
    let resolved = file.canonicalize().unwrap();
    let resolved = resolved.to_str().unwrap();
    let file = Path::new(resolved.strip_prefix(r"\\?\").unwrap_or(resolved));
    let before = result(&set, "acl_get", json!({"path": file})).await;
    result(
        &set,
        "acl_set",
        json!({"path": file, "principal": "BUILTIN\\Users", "rights": "Read"}),
    )
    .await;
    result(&set, "undo_last", json!({})).await;
    let restored = result(&set, "acl_get", json!({"path": file})).await;
    // Windows can add the automatic-inheritance marker when writing the DACL.
    if restored != before {
        assert_eq!(restored, before.replacen("D:(", "D:AI(", 1));
    }
    assert_eq!(fs::read_to_string(file).unwrap(), "ACL fixture");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_management_tools_verify_reads_and_refuse_unknown_targets() {
    let set = ToolSet::new(ToolSettings::default());
    let indexed = value(result(&set, "app_list", json!({})).await);
    assert!(
        indexed
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["Name"].is_string() && row["Id"].is_string())
    );
    let logs = value(result(&set, "eventlog_list_logs", json!({})).await);
    assert!(
        logs.as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["Name"] == "Application")
    );
    let fresh = value(
        result(
            &set,
            "eventlog_query",
            json!({"logName":"Application","maxEvents":1}),
        )
        .await,
    );
    assert!(fresh.as_array().unwrap().len() <= 1);
    let history = value(result(&set, "windows_update_history", json!({"count":1})).await);
    assert!(history.as_array().unwrap().len() <= 1);
    for (name, arguments) in [
        ("app_launch", json!({"id":"not-in-the-app-index"})),
        ("settings_open", json!({"page":"unsupported"})),
        ("control_panel_open", json!({"name":"unsupported"})),
        ("admin_tool_open", json!({"name":"cmd.exe"})),
        ("winget_install", json!({"id":"--override"})),
        (
            "python_install_package",
            json!({"name":"https://example.test/package"}),
        ),
        (
            "windows_update_install",
            json!({"ids":["b35853cf-692a-4040-a615-fcbf983b5769"]}),
        ),
        ("ui_click", json!({"reference":"unknown"})),
        ("ui_type", json!({"reference":"unknown","text":"test"})),
        (
            "ui_press_keys",
            json!({"windowId":"unknown","keys":"Ctrl+A"}),
        ),
        (
            "ui_drag",
            json!({"reference":"unknown","startX":0,"startY":0,"endX":10,"endY":10}),
        ),
        ("ui_close_window", json!({"windowId":"unknown"})),
        ("ui_screenshot", json!({"windowId":"unknown"})),
        ("paint_new_canvas", json!({"windowId":"unknown"})),
        (
            "paint_draw_shape",
            json!({"windowId":"unknown","shape":"oval","startX":0,"startY":0,"endX":10,"endY":10}),
        ),
        (
            "paint_draw_free",
            json!({"windowId":"unknown","points":[[0,0],[10,10]]}),
        ),
        (
            "paint_add_text",
            json!({"windowId":"unknown","x":0,"y":0,"text":"test"}),
        ),
        (
            "paint_save",
            json!({"windowId":"unknown","path":"not-absolute.png"}),
        ),
        ("printer_print_test_page", json!({"printer":"*"})),
        ("print_job_cancel", json!({"printer":"*"})),
        ("process_stop", json!({"processId":std::process::id()})),
    ] {
        assert!(invoke(&set, name, arguments).await.is_err(), "{name}");
    }
    let root = std::env::var_os("SystemRoot").unwrap();
    let mut child = tokio::process::Command::new(
        std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )
    .args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Seconds 30",
    ])
    .creation_flags(0x0800_0000)
    .kill_on_drop(true)
    .spawn()
    .unwrap();
    assert_eq!(
        result(
            &set,
            "process_stop",
            json!({"processId": child.id().unwrap()})
        )
        .await,
        "Process exit verified."
    );
    assert!(!child.wait().await.unwrap().success());
}

#[tokio::test]
async fn calculates_and_connects_to_loopback() {
    let set = ToolSet::new(ToolSettings::default());
    let arithmetic = result(
        &set,
        "calc_evaluate",
        json!({"expression":"-2^2 + 2^3^2 % 5"}),
    )
    .await;
    assert_eq!(value(arithmetic).as_f64(), Some(-2.0));
    assert!(
        invoke(&set, "calc_evaluate", json!({"expression": "1/0"}))
            .await
            .is_err()
    );
    assert!(invoke(&set, "calc_evaluate", json!({})).await.is_err());
    let addresses = value(result(&set, "net_dns_lookup", json!({"name":"localhost"})).await);
    assert!(
        addresses
            .as_array()
            .unwrap()
            .iter()
            .any(|ip| ip == "127.0.0.1" || ip == "::1")
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert_eq!(
        result(
            &set,
            "net_test_port",
            json!({"host":"127.0.0.1","port":port})
        )
        .await,
        format!("TCP connection succeeded: 127.0.0.1:{port}.")
    );
    assert!(listener.accept().await.is_ok());
}

#[tokio::test]
async fn agent_waits_for_approval_before_running_a_native_tool_call() {
    use octopus_core::{
        agent::{ApprovalAnswer, ApprovalPrompter},
        approval::Decision,
        chat::ChatClient,
        settings::Settings,
    };
    use std::{future::Future, pin::Pin};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    struct Prompt<'a> {
        path: &'a Path,
        calls: usize,
    }
    impl ApprovalPrompter for Prompt<'_> {
        fn ask<'a>(
            &'a mut self,
            call: &'a ToolCall,
            _: &'a Decision,
        ) -> Pin<Box<dyn Future<Output = ApprovalAnswer> + Send + 'a>> {
            assert_eq!(call.name, "fs_create_dir");
            assert!(!self.path.exists());
            self.calls += 1;
            let answer = if self.calls == 1 {
                ApprovalAnswer::Deny
            } else {
                ApprovalAnswer::Allow
            };
            Box::pin(async move { answer })
        }
    }

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("approved");
    let arguments = json!({"path": path}).to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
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
        Err(std::io::ErrorKind::NotFound.into())
    })
    .await
    .unwrap();
    let task = tokio::spawn(async move {
        for step in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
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
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["function"]["name"] == "fs_create_dir"
                        && tool["function"]["parameters"]["required"] == json!(["path"]))
            );
            let response = if step % 2 == 0 {
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call{step}"),"type":"function",
                    "function":{"name":"fs_create_dir","arguments":arguments}}]},"finish_reason":"tool_calls"}]})
            } else {
                let observation =
                    &request["messages"].as_array().unwrap().last().unwrap()["content"];
                assert_eq!(
                    observation,
                    if step == 1 {
                        "The user denied the tool call."
                    } else {
                        "Created directory."
                    }
                );
                json!({"choices":[{"delta":{"content":"Done"},"finish_reason":"stop"}]})
            };
            let data = format!("data: {response}\r\n\r\ndata: [DONE]\r\n\r\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let mut agent = Agent::new(&client, ApprovalLevel::Read);
    ToolSet::new(ToolSettings::default())
        .register(&mut agent)
        .unwrap();
    let mut prompt = Prompt {
        path: &path,
        calls: 0,
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        assert_eq!(
            agent
                .run("Create the directory", 2, &mut prompt, |_| {})
                .await
                .unwrap(),
            "Done"
        );
        assert!(!path.exists());
        assert_eq!(
            agent
                .run("Create it again", 2, &mut prompt, |_| {})
                .await
                .unwrap(),
            "Done"
        );
        assert!(path.is_dir());
        assert_eq!(prompt.calls, 2);
        task.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn file_operations_enforce_paths_and_preserve_content() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source.txt");
    let directory = root.path().join("sub");
    let copied = directory.join("copy.txt");
    let skills = root.path().join("skills");
    fs::create_dir(&skills).unwrap();
    fs::write(&source, "中文 text").unwrap();
    let set = ToolSet::new(ToolSettings {
        skills_folder: Some(skills.clone()),
        ..ToolSettings::default()
    });
    assert_eq!(
        result(&set, "fs_create_dir", json!({"path":directory})).await,
        "Created directory."
    );
    assert_eq!(
        result(
            &set,
            "fs_copy",
            json!({"source":source,"destination":copied})
        )
        .await,
        "Copied file."
    );
    assert!(
        invoke(
            &set,
            "fs_copy",
            json!({"source":source,"destination":copied})
        )
        .await
        .is_err()
    );
    assert!(
        invoke(
            &set,
            "fs_copy",
            json!({"source":source,"destination":skills.join("copy.txt")})
        )
        .await
        .is_err()
    );
    assert_eq!(
        result(&set, "fs_read_text", json!({"path":copied})).await,
        "中文 text"
    );
    let rows = value(result(&set, "fs_list_dir", json!({"path":directory})).await);
    assert_eq!(rows[0]["FullName"], json!(copied));
    assert_eq!(rows[0]["Folder"], false);
    assert_eq!(rows[0]["Size"], fs::metadata(&source).unwrap().len());
    assert!(rows[0]["LastWriteTimeUtc"].as_str().unwrap().ends_with('Z'));
    let hits = value(
        result(
            &set,
            "fs_find_files",
            json!({"root":root.path(),"pattern":"S?URCE.TXT","minimumSize":1}),
        )
        .await,
    );
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["FullName"], json!(source));
    assert_eq!(hits[0]["Length"], rows[0]["Size"]);
    let secret = root.path().join("auth.json");
    fs::write(&secret, "{}").unwrap();
    assert_eq!(
        invoke(&set, "fs_read_text", json!({"path":secret}))
            .await
            .unwrap_err(),
        "Credential paths cannot be read."
    );
    let binary = root.path().join("binary");
    fs::write(&binary, [1, 0, 2]).unwrap();
    assert_eq!(
        invoke(&set, "fs_read_text", json!({"path":binary}))
            .await
            .unwrap_err(),
        "Only text files can be read."
    );
    #[cfg(windows)]
    {
        let moved = directory.join("moved.txt");
        assert_eq!(
            result(
                &set,
                "fs_move",
                json!({"source":copied,"destination":moved})
            )
            .await,
            "Moved."
        );
        assert!(
            invoke(
                &set,
                "fs_move",
                json!({"source":source,"destination":moved})
            )
            .await
            .is_err()
        );
        assert!(!copied.exists());
        let permissions = result(&set, "acl_get", json!({"path":moved})).await;
        assert!(permissions.contains("O:") && permissions.contains("D:"));
        assert_eq!(
            result(&set, "fs_delete", json!({"path":moved})).await,
            "Sent to Recycle Bin."
        );
        assert!(!moved.exists());
        assert!(
            invoke(&set, "fs_delete", json!({"path":root.path()}))
                .await
                .is_err()
        );
        assert!(
            invoke(
                &set,
                "fs_read_text",
                json!({"path":format!("{}:stream", source.display())})
            )
            .await
            .is_err()
        );
    }
}

fn office(path: &Path, parts: &[(&str, impl AsRef<[u8]>)]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    for (name, xml) in parts {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(xml.as_ref()).unwrap();
    }
    zip.finish().unwrap();
}

#[tokio::test]
async fn office_images_are_scaled_paginated_and_attached_as_png() {
    let folder = tempfile::tempdir().unwrap();
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2000, 1000)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let png = png.into_inner();
    let document = folder.path().join("figures.docx");
    let picture = r#"<p><drawing><docPr descr="Test chart"/><blip embed="r1"/></drawing></p>"#;
    let doc = format!(
        r#"<document><body><p><drawing><blip embed="invalid"/></drawing></p>{}</body></document>"#,
        picture.repeat(6)
    );
    office(&document, &[
        ("word/document.xml", doc.as_bytes()),
        ("word/_rels/document.xml.rels", br#"<Relationships><Relationship Id="r1" Target="media/one.png" Type="type/image"/><Relationship Id="invalid" Target="media/invalid.wmf" Type="type/image"/></Relationships>"#),
        ("word/media/one.png", &png),
        ("word/media/invalid.wmf", b"invalid"),
    ]);
    let set = ToolSet::new(ToolSettings::default());
    let first = invoke_output(
        &set,
        "fs_read_document",
        json!({"path":document,"includeImages":true}),
    )
    .await
    .unwrap();
    assert!(first.text.contains("[image 7: Test chart]"));
    assert!(
        first
            .text
            .ends_with("Images: 5 attached, 1 skipped; next startImage=7")
    );
    assert_eq!(first.png_images.len(), 5);
    let decoded =
        image::load_from_memory_with_format(&first.png_images[0], image::ImageFormat::Png).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (1568, 784));
    let second = invoke_output(
        &set,
        "fs_read_document",
        json!({"path":document,"includeImages":true,"startImage":7}),
    )
    .await
    .unwrap();
    assert_eq!(second.png_images.len(), 1);
    assert!(second.text.ends_with("Images: 1 attached, 0 skipped"));
    let text = invoke_output(&set, "fs_read_document", json!({"path":document}))
        .await
        .unwrap();
    assert!(text.png_images.is_empty());
    assert!(!text.text.contains("Images:"));

    let slides = folder.path().join("deck.pptx");
    office(&slides, &[
        ("ppt/presentation.xml", br#"<presentation xmlns:r="urn:r"><sldIdLst><sldId r:id="r1"/></sldIdLst></presentation>"#.as_slice()),
        ("ppt/_rels/presentation.xml.rels", br#"<Relationships><Relationship Id="r1" Target="slides/slide.xml" Type="type/slide"/></Relationships>"#),
        ("ppt/slides/slide.xml", br#"<sld><cSld><spTree><pic><blip embed="r2"/></pic></spTree></cSld></sld>"#),
        ("ppt/slides/_rels/slide.xml.rels", br#"<Relationships><Relationship Id="r2" Target="../media/test.png" Type="type/image"/></Relationships>"#),
        ("ppt/media/test.png", &png),
    ]);
    let sheet = folder.path().join("sheet.xlsx");
    office(&sheet, &[
        ("xl/workbook.xml", br#"<workbook xmlns:r="urn:r"><sheets><sheet name="Chart" r:id="r1"/></sheets></workbook>"#.as_slice()),
        ("xl/_rels/workbook.xml.rels", br#"<Relationships><Relationship Id="r1" Target="worksheets/sheet.xml" Type="type/worksheet"/></Relationships>"#),
        ("xl/worksheets/sheet.xml", br#"<worksheet><sheetData><row><c><v>42</v></c></row></sheetData></worksheet>"#),
        ("xl/worksheets/_rels/sheet.xml.rels", br#"<Relationships><Relationship Id="r2" Target="../drawings/drawing.xml" Type="type/drawing"/></Relationships>"#),
        ("xl/drawings/drawing.xml", br#"<worksheetDrawing><oneCellAnchor><from><row>0</row></from><pic><blip embed="r3"/></pic></oneCellAnchor></worksheetDrawing>"#),
        ("xl/drawings/_rels/drawing.xml.rels", br#"<Relationships><Relationship Id="r3" Target="../media/test.png" Type="type/image"/></Relationships>"#),
        ("xl/media/test.png", &png),
    ]);
    for path in [slides, sheet] {
        let value = invoke_output(
            &set,
            "fs_read_document",
            json!({"path":path,"includeImages":true}),
        )
        .await
        .unwrap();
        assert_eq!(value.png_images.len(), 1, "{}", value.text);
        assert!(value.text.contains("[image 1]"));
    }
}

#[tokio::test]
async fn reads_searches_and_outlines_office_documents() {
    let dir = tempfile::tempdir().unwrap();
    let word = dir.path().join("notes.docx");
    let slides = dir.path().join("deck.pptx");
    let sheet = dir.path().join("table.xlsx");
    office(
        &word,
        &[(
            "word/document.xml",
            r#"<document><body>
        <p><pPr><pStyle val="Heading1"/></pPr><r><t>標題</t></r></p>
        <p><r><t>A &amp; B &#x4E2D;文字</t></r></p>
        <p><pPr><pStyle val="Heading2"/></pPr><r><t>Notes</t></r></p>
        <tbl><tr><tc><p><r><t>key</t></r></p></tc><tc><p><r><t>value</t></r></p></tc></tr></tbl>
        </body></document>"#,
        )],
    );
    office(
        &slides,
        &[
            (
                "ppt/presentation.xml",
                r#"<p:presentation xmlns:p="urn:p" xmlns:r="urn:r"><p:sldIdLst><p:sldId r:id="r7" id="256"/></p:sldIdLst></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<Relationships><Relationship Id="r7" Target="slides/slide7.xml" Type="type/slide"/></Relationships>"#,
            ),
            (
                "ppt/slides/slide7.xml",
                r#"<sld><cSld><spTree><sp><nvSpPr><nvPr><ph type="title"/></nvPr></nvSpPr><txBody><p><r><t>Slide Title</t></r></p><p><r><t>Second line</t></r></p></txBody></sp><pic><cNvPr descr="Diagram"/><blip embed="image1"/></pic></spTree></cSld></sld>"#,
            ),
            (
                "ppt/slides/_rels/slide7.xml.rels",
                r#"<Relationships><Relationship Id="image1" Target="../media/picture.png" Type="type/image"/><Relationship Id="speaker" Target="../notesSlides/notes.xml" Type="type/notesSlide"/></Relationships>"#,
            ),
            ("ppt/media/picture.png", ""),
            (
                "ppt/notesSlides/notes.xml",
                "<notes><p><r><t>Speaker notes</t></r></p></notes>",
            ),
        ],
    );
    office(
        &sheet,
        &[
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="urn:r"><sheets><sheet name="Data" sheetId="5" r:id="r2"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="r2" Target="worksheets/sheet2.xml" Type="type/worksheet"/><Relationship Id="r3" Target="sharedStrings.xml" Type="type/sharedStrings"/><Relationship Id="r4" Target="styles.xml" Type="type/styles"/></Relationships>"#,
            ),
            ("xl/sharedStrings.xml", "<sst><si><t>Key</t></si></sst>"),
            (
                "xl/styles.xml",
                r#"<styleSheet><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>"#,
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<worksheet><sheetData><row><c r="A1" t="s"><v>0</v></c><c r="C1" t="inlineStr"><is><t>Value</t></is></c></row><row><c r="A2"><v>42</v></c><c r="B2" s="1"><v>45000</v></c></row></sheetData></worksheet>"#,
            ),
        ],
    );
    let set = ToolSet::new(ToolSettings::default());
    let line = documents::LINE_END;
    let ppt_text = format!(
        "Slide Title{line}Second line{line}[image 1: Diagram]{line}Notes: Speaker notes{line}"
    );
    let sheet_text = "Key\t\tValue\n42\t2023-03-15T00:00:00";
    for (path, outline, contents) in [
        (
            &word,
            format!("2: Notes ({} characters, 0 images)", 14 + line.len() * 2),
            format!("--- section 1: 標題 ---\n標題{line}A & B 中文字{line}"),
        ),
        (
            &slides,
            format!(
                "1: Slide TitleSecond line ({} characters, 1 images)",
                ppt_text.len()
            ),
            format!("--- section 1: Slide TitleSecond line ---\n{ppt_text}"),
        ),
        (
            &sheet,
            format!(
                "1: Data: Key\t\tValue ({} characters, 0 images)",
                sheet_text.len()
            ),
            format!("--- section 1: Data: Key\t\tValue ---\n{sheet_text}"),
        ),
    ] {
        let actual = result(&set, "fs_read_document_outline", json!({"path":path})).await;
        assert!(
            actual.contains(&outline),
            "{actual:?} must contain {outline:?}"
        );
        assert_eq!(
            result(&set, "fs_read_document", json!({"path":path})).await,
            contents
        );
    }
    let search = result(
        &set,
        "fs_search_document",
        json!({"path":word,"query":"中文","top":2}),
    )
    .await;
    assert!(search.starts_with("Section 1: 標題; chunk 1; score "));
    assert!(search.ends_with(&format!("A & B 中文字{line}\n")));
    let malicious = dir.path().join("external.docx");
    office(
        &malicious,
        &[(
            "word/document.xml",
            r#"<!DOCTYPE body [<!ENTITY external SYSTEM "file:///C:/secret.txt">]><document><body><p><t>&external;</t></p></body></document>"#,
        )],
    );
    assert!(
        invoke(&set, "fs_read_document", json!({"path":malicious}))
            .await
            .unwrap_err()
            .contains("DTD")
    );
}

#[tokio::test]
async fn reads_pdf_through_pdfium() {
    let Some(library) = std::env::var_os("AXON_TEST_PDFIUM") else {
        eprintln!("Set AXON_TEST_PDFIUM to exercise the native PDFium library.");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.pdf");
    let stream = "BT /F1 12 Tf 40 100 Td (Axon PDF fixture) Tj ET";
    let pdf = pdf_fixture(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 320 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".into(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ]);
    fs::write(&path, pdf).unwrap();
    let set = ToolSet::new(ToolSettings {
        pdfium_library: Some(library.into()),
        ..ToolSettings::default()
    });
    let line = documents::LINE_END;
    let length = 16 + line.len();
    assert_eq!(
        result(&set, "fs_read_document_outline", json!({"path":path})).await,
        format!(
            "Type: .pdf; sections: 1; characters: {length}\n1: Section 1 ({length} characters, 0 images)\n"
        )
    );
    assert_eq!(
        result(&set, "fs_read_document", json!({"path":path})).await,
        format!("--- section 1: Section 1 ---\nAxon PDF fixture{line}")
    );
    assert!(
        result(
            &set,
            "fs_search_document",
            json!({"path":path,"query":"fixture"})
        )
        .await
        .starts_with("Section 1: Section 1; chunk 1; score ")
    );

    let path = dir.path().join("bookmarks.pdf");
    let text = "BT /F1 12 Tf 20 250 Td (alpha content) Tj 0 -100 Td (beta content) Tj ET";
    fs::write(&path, pdf_fixture(&[
        "<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()),
        "<< /Type /Outlines /First 7 0 R /Last 8 0 R /Count 2 >>".into(),
        "<< /Title (Alpha) /Parent 6 0 R /Next 8 0 R /Dest [3 0 R /XYZ null 270 null] >>".into(),
        "<< /Title (Beta) /Parent 6 0 R /Prev 7 0 R /Dest [3 0 R /XYZ null 170 null] >>".into(),
    ])).unwrap();
    let outline = result(&set, "fs_read_document_outline", json!({"path":path})).await;
    assert!(
        outline.contains("1: Alpha") && outline.contains("2: Beta"),
        "{outline}"
    );
    let first = result(&set, "fs_read_document", json!({"path":path,"section":1})).await;
    let second = result(&set, "fs_read_document", json!({"path":path,"section":2})).await;
    assert!(
        first.contains("alpha content") && !first.contains("beta content"),
        "{first}"
    );
    assert!(second.contains("beta content"), "{second}");

    let path = dir.path().join("images.pdf");
    let draw = "q 30 0 0 30 40 40 cm /Fm Do Q";
    let nested = "/Picture Do";
    fs::write(&path, pdf_fixture(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /XObject << /Fm 5 0 R >> >> /Contents 4 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{draw}\nendstream", draw.len()),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /XObject << /Picture 6 0 R >> >> /Length {} >>\nstream\n{nested}\nendstream", nested.len()),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /ASCIIHexDecode /Length 7 >>\nstream\nFF0000>\nendstream".into(),
    ])).unwrap();
    let result = invoke_output(
        &set,
        "fs_read_document",
        json!({"path":path,"includeImages":true}),
    )
    .await
    .unwrap();
    assert_eq!(result.png_images.len(), 1, "{}", result.text);
    assert!(result.text.contains("[image 1]"));
    assert!(result.text.ends_with("Images: 1 attached, 0 skipped"));
    let image = image::load_from_memory_with_format(&result.png_images[0], image::ImageFormat::Png)
        .unwrap()
        .to_rgb8();
    assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0]);
}

fn pdf_fixture(objects: &[String]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    let count = objects.len() + 1;
    write!(pdf, "xref\n0 {count}\n0000000000 65535 f \n").unwrap();
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    pdf
}

#[cfg(windows)]
#[tokio::test]
async fn reads_native_windows_system_information() {
    let set = ToolSet::new(ToolSettings::default());
    for (name, args, field) in [
        ("disk_get_usage", json!({}), "TotalSize"),
        (
            "process_list",
            json!({"name":"octopus_tools"}),
            "WorkingSetSize",
        ),
        ("service_list", json!({"name":"EventLog"}), "StartMode"),
    ] {
        let data = value(result(&set, name, args).await);
        assert!(!data[0][field].is_null(), "{name}");
    }
    let data = value(result(&set, "system_get_info", json!({})).await);
    assert!(
        data["OS"][0]["Caption"]
            .as_str()
            .unwrap()
            .contains("Windows")
    );
    let data = value(result(&set, "system_get_performance", json!({})).await);
    assert!(!data["Memory"][0]["FreePhysicalMemory"].is_null());
    assert!(data["TopCpu"].as_array().unwrap().len() <= 5);
    let adapters = value(result(&set, "net_get_config", json!({})).await);
    assert!(
        adapters
            .as_array()
            .unwrap()
            .iter()
            .all(|adapter| adapter["Name"].is_string()
                && adapter["Addresses"].is_array()
                && adapter["Gateway"].is_array()
                && adapter["DNS"].is_array())
    );
    for loopback in ["127.0.0.1", "::1"] {
        let ping = value(result(&set, "net_ping", json!({"host":loopback})).await);
        assert_eq!(ping["Status"], "Success");
        assert_eq!(ping["Address"], loopback);
        assert!(ping["RoundtripTime"].is_u64());
    }
    let printers = value(result(&set, "printer_list", json!({})).await);
    assert!(
        printers
            .as_array()
            .unwrap()
            .iter()
            .all(|printer| printer["Name"].is_string())
    );
    assert_eq!(
        result(
            &set,
            "print_queue_list",
            json!({"printer":"Axon test printer missing"})
        )
        .await,
        "[]"
    );
    let data = value(result(&set, "registry_read", json!({"path":"HKLM\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion","name":"ProductName"})).await);
    assert_eq!(data["Type"], "REG_SZ");
    assert!(data["Value"].as_str().unwrap().contains("Windows"));
    assert_eq!(
        result(
            &set,
            "registry_read",
            json!({"path":"HKCU\\Software","name":"Missing Axon test registry value"})
        )
        .await,
        "null"
    );
    let wallpaper = value(result(&set, "wallpaper_get", json!({})).await);
    assert_eq!(wallpaper.as_array().unwrap().len(), 3);
    let theme = value(result(&set, "theme_get", json!({})).await);
    assert_eq!(
        value(theme["Mode"].as_str().unwrap().to_owned())
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let themes = value(result(&set, "theme_list", json!({})).await);
    assert!(
        themes.as_array().unwrap().iter().all(|path| path
            .as_str()
            .unwrap()
            .to_lowercase()
            .ends_with(".theme"))
    );
    let plans = result(&set, "power_plan_list", json!({})).await;
    assert!(
        regex::Regex::new(r"(?i)[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
            .unwrap()
            .is_match(&plans)
    );
    assert!(
        invoke(&set, "clipboard_set", json!({"text":"invalid\0text"}))
            .await
            .is_err()
    );
    let windows = value(result(&set, "ui_list_windows", json!({})).await);
    assert!(windows.as_array().unwrap().len() <= 20);
    for name in ["ui_snapshot", "ui_read_text", "ui_focus_window"] {
        assert!(
            invoke(&set, name, json!({"windowId":"unknown"}))
                .await
                .is_err(),
            "{name}"
        );
    }
    match invoke(&set, "volume_get", json!({})).await {
        Ok(output) => {
            let data = value(output);
            assert!(!data["FriendlyName"].as_str().unwrap().is_empty());
            assert!((0.0..=100.0).contains(&data["Level"].as_f64().unwrap()));
            assert!(data["Mute"].is_boolean());
        }
        Err(failure) if failure.contains("0x80070490") => {
            eprintln!("No default WASAPI output device: {failure}")
        }
        Err(failure) => panic!("volume_get: {failure}"),
    }
}
