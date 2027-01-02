use octopus_core::{
    approval::{ApprovalPolicy, Decision, Outcome, RiskLevel, ToolCall, ToolRisk},
    settings::{
        ApprovalLevel, ArgsSchemaMode, EndpointApi, Settings, StepMode, is_loopback,
        may_send_secret,
    },
    updates::{APP_ARM64, APP_X64, LEGACY_APP_X64, ReleaseInfo, Version, parse_sha256},
};
use serde_json::{Map, Value, json};
use url::Url;

#[test]
fn defaults_match_model_settings() {
    let settings = Settings::load(r#"{"Models":{"Endpoints":{},"Chat":null}}"#).unwrap();
    let endpoint = settings.models.chat_endpoint().unwrap();
    assert_eq!(endpoint.base_url, "http://localhost:11434/v1");
    assert_eq!(endpoint.api, EndpointApi::Automatic);
    assert_eq!(settings.models.chat.model, "auto");
    assert_eq!(settings.models.chat.step_mode, StepMode::Structured);
    assert_eq!(settings.models.chat.args_schema, ArgsSchemaMode::PerTool);
    assert_eq!(settings.models.chat.max_active_tools, 14);
    assert_eq!(
        settings.models.chat.reasoning_effort.as_deref(),
        Some("medium")
    );
    assert_eq!(settings.models.chat.approval_level(), ApprovalLevel::Read);
}

#[test]
fn compatibility_fields_and_mesh_survive_round_trip() {
    let mesh = json!({"Mode":"PeerToPeer", "Consensus":{"Voters":["node1"], "VoterId":"node1"}});
    let source = json!({
        "Models": {
            "endpoints": {
                "Cloud": {"baseUrl":"https://api.example.com/v1", "api":"responses", "contextWindows":{"m2":32768}}
            },
            "chat": {
                "endpoint":"Cloud", "model":"m1", "contextWindow":8192,
                "stepMode":1, "argsSchema":"Free", "approvalLevel":"local",
                "mesh":mesh, "FutureField": true,
                "mcpServers":[{"name":"test", "command":"sample", "args":["one"]}]
            }
        }
    });
    let settings = Settings::load(&source.to_string()).unwrap();
    let endpoint = settings.models.chat_endpoint().unwrap();
    assert_eq!(endpoint.api, EndpointApi::Responses);
    assert_eq!(endpoint.context_windows["m1"], 8192);
    assert_eq!(endpoint.context_windows["m2"], 32768);
    let chat = &settings.models.chat;
    assert_eq!(chat.step_mode, StepMode::Native);
    assert_eq!(chat.args_schema, ArgsSchemaMode::Free);
    assert_eq!(chat.approval_level(), ApprovalLevel::Local);
    assert_eq!(chat.mcp_servers[0].args, ["one"]);
    assert!(chat.mcp_servers[0].enabled);
    let persisted = serde_json::to_value(settings).unwrap();
    let chat = &persisted["Models"]["Chat"];
    assert_eq!(chat["Mesh"], mesh);
    assert_eq!(chat["FutureField"], true);
    assert_eq!(chat["ApprovalLevel"], "Local");
    assert!(chat.get("ContextWindow").is_none());
}

#[test]
fn ignores_legacy_default_window_and_keeps_per_model_override() {
    for (legacy, own) in [(16384, None), (8192, Some(32768))] {
        let sizes = own.map_or_else(|| json!({}), |size| json!({"m1":size}));
        let raw = json!({"Models":{
            "Endpoints":{"local":{"BaseUrl":"http://localhost/v1","ContextWindows":sizes}},
            "Chat":{"Model":"m1","ContextWindow":legacy}
        }});
        let settings = Settings::load(&raw.to_string()).unwrap();
        assert_eq!(
            settings
                .models
                .chat_endpoint()
                .unwrap()
                .context_windows
                .get("m1")
                .copied(),
            own
        );
    }
}

#[test]
fn legacy_approval_flags_follow_explicit_level() {
    for (read, all, level) in [
        (false, false, ApprovalLevel::Ask),
        (true, false, ApprovalLevel::Read),
        (true, true, ApprovalLevel::All),
        (false, true, ApprovalLevel::All),
    ] {
        let raw = json!({"Models":{"Chat":{"AutoApproveTools":read,"ApproveAllTools":all}}});
        let mut settings = Settings::load(&raw.to_string()).unwrap();
        assert_eq!(settings.models.chat.approval_level(), level);
        settings.models.chat.approval_level = Some(ApprovalLevel::Local);
        assert_eq!(settings.models.chat.approval_level(), ApprovalLevel::Local);
    }
}

#[test]
fn endpoint_secret_transport_matches_loopback_rules() {
    for (address, local, permits_secret) in [
        ("http://localhost:11434/v1", true, true),
        ("http://127.0.0.1:8000/v1", true, true),
        ("http://[::1]:1234/v1", true, true),
        ("http://192.168.1.20:8000/v1", false, false),
        ("https://api.example.com/v1", false, true),
    ] {
        let url = Url::parse(address).unwrap();
        assert_eq!(is_loopback(&url), local);
        assert_eq!(may_send_secret(&url), permits_secret);
    }
}

#[test]
fn approval_matrix_matches_existing_levels() {
    for (level, expected) in [
        (
            ApprovalLevel::Ask,
            [false, false, false, false, false, false],
        ),
        (
            ApprovalLevel::Read,
            [true, false, false, false, false, false],
        ),
        (
            ApprovalLevel::Local,
            [true, true, false, false, true, false],
        ),
        (ApprovalLevel::All, [true, true, true, true, true, true]),
    ] {
        let mut policy = ApprovalPolicy::new(level, Some("api.example.com".into()));
        for ((name, risk, outbound, policy_driven), expected) in [
            ("fs_list", RiskLevel::Read, false, false),
            ("wallpaper_set", RiskLevel::Change, false, false),
            ("fs_delete", RiskLevel::Danger, false, false),
            ("send", RiskLevel::Change, true, false),
            ("fs_read_text", RiskLevel::Read, false, true),
            ("mystery", RiskLevel::Danger, false, true),
        ]
        .into_iter()
        .zip(expected)
        {
            if name != "mystery" {
                policy.add_tool(
                    name.into(),
                    ToolRisk {
                        level: risk,
                        outbound,
                        policy_driven,
                    },
                );
            }
            let call = call(name, Map::new());
            assert_eq!(
                policy.decide(&call).outcome == Outcome::AutoApprove,
                expected,
                "{level:?} {name}"
            );
        }
        for name in [
            "fs_read_document_outline",
            "fs_search_document",
            "fs_read_document",
        ] {
            let call = call(name, Map::new());
            policy.allow_for_conversation(&call);
            let decision = policy.decide(&call);
            assert!(!decision.allow_for_conversation);
            if level == ApprovalLevel::All {
                assert_eq!(decision, Decision::AUTO);
            } else {
                assert_eq!(decision.outcome, Outcome::Ask);
                assert_eq!(
                    decision.note.as_deref(),
                    Some("The content will be sent to api.example.com.")
                );
            }
        }
    }
}

#[test]
fn conversation_grant_never_covers_arguments_and_can_reset() {
    let mut policy = ApprovalPolicy::new(ApprovalLevel::Read, Some("api.example.com".into()));
    policy.add_tool(
        "fs_read_text".into(),
        ToolRisk {
            level: RiskLevel::Read,
            outbound: false,
            policy_driven: true,
        },
    );
    let empty = call("fs_read_text", Map::new());
    let with_path = call(
        "fs_read_text",
        Map::from_iter([("path".into(), json!("a.txt"))]),
    );
    assert!(policy.decide(&empty).allow_for_conversation);
    assert!(!policy.decide(&with_path).allow_for_conversation);
    policy.allow_for_conversation(&empty);
    assert_eq!(policy.decide(&empty).outcome, Outcome::AutoApprove);
    assert_eq!(policy.decide(&with_path).outcome, Outcome::Ask);
    policy.reset();
    assert_eq!(policy.decide(&empty).outcome, Outcome::Ask);
}

fn call(name: &str, arguments: Map<String, Value>) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn release_requires_executable_and_https_checksum_for_requested_architecture() {
    let mut release = json!({
        "tag_name":"rust-v2.3.4.0", "html_url":"https://example.com/2.3.4",
        "assets":[
            {"name":APP_ARM64, "browser_download_url":"https://example.com/arm64"},
            {"name":format!("{APP_ARM64}.sha256"), "browser_download_url":"https://example.com/arm64.sha256"}
        ]
    });
    let info = ReleaseInfo::parse(&release.to_string(), APP_ARM64).unwrap();
    assert_eq!(info.version, Version(2, 3, 4));
    assert!(info.should_prompt(Version(2, 3, 3), None));
    assert!(!info.should_prompt(Version(2, 3, 3), Some("V2.3.4")));
    assert!(ReleaseInfo::parse(&release.to_string(), APP_X64).is_none());
    release["assets"][1]["browser_download_url"] = json!("http://example.com/arm64.sha256");
    assert!(ReleaseInfo::parse(&release.to_string(), APP_ARM64).is_none());
    let hash = "a".repeat(64);
    let line = format!(" {hash}  {APP_ARM64}");
    assert_eq!(parse_sha256(&line).unwrap(), hash);
    assert!(parse_sha256("sample").is_err());
}

#[test]
fn rust_installer_requires_a_rust_release_tag() {
    let asset = APP_X64;
    let mut release = json!({"tag_name": "v2.0.0", "html_url": "https://example.com/release",
        "assets": [{"name": asset, "browser_download_url": "https://example.com/setup"},
          {"name": format!("{asset}.sha256"), "browser_download_url": "https://example.com/setup.sha256"}]});
    assert!(ReleaseInfo::parse(&release.to_string(), asset).is_none());
    release["tag_name"] = "rust-v2.0.0".into();
    assert_eq!(
        ReleaseInfo::parse(&release.to_string(), asset)
            .unwrap()
            .version,
        Version(2, 0, 0)
    );
    assert!(ReleaseInfo::parse(&release.to_string(), LEGACY_APP_X64).is_none());
    release["assets"][0]["name"] = json!(LEGACY_APP_X64);
    release["assets"][1]["name"] = json!(format!("{LEGACY_APP_X64}.sha256"));
    assert!(ReleaseInfo::parse(&release.to_string(), LEGACY_APP_X64).is_some());
}
