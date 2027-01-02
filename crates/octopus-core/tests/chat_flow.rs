use futures_util::future::BoxFuture;
use octopus_core::{
    agent::{Agent, AgentError, ApprovalAnswer, ApprovalPrompter, ToolOutput},
    approval::{Decision, RiskLevel, ToolCall, ToolRisk},
    chat::{ChatClient, ChatError, ToolDefinition},
    mcp::McpServer,
    settings::{ApprovalLevel, EndpointApi, McpServerSettings, Settings},
};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn serve(
    count: usize,
    mut reply: impl FnMut(usize, &str, Value) -> Response + Send + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        for step in 0..count {
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("Request {step} did not arrive: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (request, body) = read_request(&stream);
            reply(step, &request, body).write(stream);
        }
    });
    (address, task)
}

fn read_request(stream: &TcpStream) -> (String, Value) {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
        request.push_str(&header);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (request, body)
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: String,
}

impl Response {
    fn write(self, mut stream: TcpStream) {
        write!(
            stream,
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.status,
            self.content_type,
            self.body.len(),
            self.body
        )
        .unwrap();
    }
}

fn sse(events: &[Value], done: bool) -> Response {
    let mut body: String = events
        .iter()
        .map(|event| format!("data: {event}\r\n\r\n"))
        .collect();
    if done {
        body.push_str("data: [DONE]\r\n\r\n");
    }
    Response {
        status: "200 OK",
        content_type: "text/event-stream",
        body,
    }
}

fn chat_text(text: &str) -> Response {
    sse(
        &[json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})],
        true,
    )
}

fn chat_call(name: &str, arguments: &str, done: bool) -> Response {
    sse(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":name,"arguments":"{"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":&arguments[1..]}}]},"finish_reason":"tool_calls"}]}),
        ],
        done,
    )
}

async fn connect(base: &str, api: EndpointApi) -> Result<ChatClient, ChatError> {
    let settings = Settings::load(
        &json!({"Models":{
            "Endpoints":{"local":{"BaseUrl":format!("{base}/v1/"),"Api":api}},
        "Chat":{"Model":"fixture","Thinking":false,"StepMode":"Native"}
        }})
        .to_string(),
    )
    .unwrap();
    ChatClient::connect(&settings.models, &no_secrets).await
}

fn no_secrets(_: &str) -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Unexpected credential lookup",
    ))
}

struct Prompt {
    deny: bool,
    calls: usize,
}

impl ApprovalPrompter for Prompt {
    fn ask<'a>(
        &'a mut self,
        _call: &'a ToolCall,
        _decision: &'a Decision,
    ) -> BoxFuture<'a, ApprovalAnswer> {
        self.calls += 1;
        Box::pin(async {
            if self.deny {
                ApprovalAnswer::Deny
            } else {
                ApprovalAnswer::Allow
            }
        })
    }
}

fn register_test_tool(agent: &mut Agent<'_>) -> Arc<AtomicUsize> {
    let invocations = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&invocations);
    agent
        .add_tool(
            ToolDefinition {
                name: "test_change".into(),
                description: "Test only.".into(),
                parameters: json!({"type":"object", "properties":{"path":{"type":"string"}}}),
            },
            ToolRisk {
                level: RiskLevel::Change,
                outbound: false,
                policy_driven: false,
            },
            Box::new(move |call| {
                counter.fetch_add(1, Ordering::SeqCst);
                let text = format!("changed {}", call.arguments["path"].as_str().unwrap());
                Box::pin(async move { Ok(text) })
            }),
        )
        .unwrap();
    invocations
}

#[tokio::test]
async fn chat_completions_runs_only_approved_tool_calls() {
    for deny in [true, false] {
        let (endpoint, server) = serve(2, move |step, request, body| {
            assert!(request.starts_with("POST /v1/chat/completions "));
            assert_eq!(body["model"], "fixture");
            if step == 0 {
                assert_eq!(body["tools"][0]["function"]["name"], "test_change");
                chat_call("test_change", r#"{"path":"測試.txt"}"#, true)
            } else {
                let result = &body["messages"][2];
                assert_eq!(result["role"], "tool");
                assert_eq!(result["tool_call_id"], "c1");
                assert_eq!(
                    result["content"],
                    if deny {
                        "The user denied the tool call."
                    } else {
                        "changed 測試.txt"
                    }
                );
                chat_text("完成")
            }
        });
        let client = connect(&endpoint, EndpointApi::ChatCompletions)
            .await
            .unwrap();
        let mut agent = Agent::new(&client, ApprovalLevel::Read);
        let invocations = register_test_tool(&mut agent);
        let mut prompter = Prompt { deny, calls: 0 };
        let mut text = String::new();
        let result = agent
            .run("test", 2, &mut prompter, |delta| text.push_str(delta))
            .await
            .unwrap();
        assert_eq!(result, "完成");
        assert_eq!(text, "完成");
        assert_eq!(prompter.calls, 1);
        assert_eq!(invocations.load(Ordering::SeqCst), usize::from(!deny));
        server.join().unwrap();
    }
}

#[tokio::test]
async fn incomplete_stream_cannot_prompt_or_execute_tool() {
    let (endpoint, server) = serve(1, |_, _, _| {
        chat_call("test_change", r#"{"path":"test.txt"}"#, false)
    });
    let client = connect(&endpoint, EndpointApi::ChatCompletions)
        .await
        .unwrap();
    let mut agent = Agent::new(&client, ApprovalLevel::All);
    let invocations = register_test_tool(&mut agent);
    let mut prompter = Prompt {
        deny: false,
        calls: 0,
    };
    let error = agent
        .run("test", 2, &mut prompter, |_| {})
        .await
        .unwrap_err();
    assert!(matches!(error, AgentError::Chat(ChatError::Incomplete)));
    assert_eq!(prompter.calls, 0);
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    server.join().unwrap();
}

#[tokio::test]
async fn structured_mode_retries_invalid_steps_and_uses_tool_schema() {
    let (endpoint, server) = serve(3, |step, _, body| {
        let schema = &body["response_format"]["json_schema"]["schema"]["anyOf"];
        assert_eq!(schema[0]["properties"]["action"]["const"], "test_change");
        assert!(body.get("tools").is_none());
        match step {
            0 => chat_text("invalid"),
            1 => chat_text(r#"{"thought":"","action":"test_change","args":{"path":"a{b}.txt"}}"#),
            _ => {
                let observation: Value =
                    serde_json::from_str(body["messages"][3]["content"].as_str().unwrap()).unwrap();
                assert_eq!(observation["observation"]["output"], "changed a{b}.txt");
                chat_text(r#"{"thought":"","action":"final_answer","answer":"Completed"}"#)
            }
        }
    });
    let settings = Settings::load(
        &json!({"Models":{
            "Endpoints":{"local":{"BaseUrl":format!("{endpoint}/v1"),"Api":"ChatCompletions"}}
        }})
        .to_string(),
    )
    .unwrap();
    let client = ChatClient::connect(&settings.models, &no_secrets)
        .await
        .unwrap();
    let mut agent = Agent::new(&client, ApprovalLevel::Read);
    let invocations = register_test_tool(&mut agent);
    let mut prompter = Prompt {
        deny: false,
        calls: 0,
    };
    let mut displayed = String::new();
    let result = agent
        .run("test", 2, &mut prompter, |delta| displayed.push_str(delta))
        .await
        .unwrap();
    assert_eq!(displayed, "Completed");
    assert_eq!(result, "Completed");
    assert_eq!(prompter.calls, 1);
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    server.join().unwrap();
}

#[tokio::test]
async fn responses_uses_function_output_and_stateless_history() {
    let (endpoint, server) = serve(2, |step, request, body| {
        assert!(request.starts_with("POST /v1/responses "));
        assert_eq!(body["store"], false);
        if step == 0 {
            assert_eq!(body["tools"][0]["name"], "test_change");
            sse(
                &[json!({"type":"response.completed","response":{"output":[
                    {"type":"function_call","id":"fc1","call_id":"c1","name":"test_change","arguments":"{\"path\":\"a.txt\"}"}
                ]}})],
                false,
            )
        } else {
            assert_eq!(body["input"][1]["type"], "function_call");
            assert_eq!(
                body["input"][2],
                json!({"type":"function_call_output","call_id":"c1","output":"changed a.txt"})
            );
            sse(
                &[
                    json!({"type":"response.output_text.delta","delta":"Done"}),
                    json!({"type":"response.completed","response":{"output":[]}}),
                ],
                false,
            )
        }
    });
    let client = connect(&endpoint, EndpointApi::Responses).await.unwrap();
    let mut agent = Agent::new(&client, ApprovalLevel::Local);
    let invocations = register_test_tool(&mut agent);
    let mut prompter = Prompt {
        deny: true,
        calls: 0,
    };
    assert_eq!(
        agent.run("test", 2, &mut prompter, |_| {}).await.unwrap(),
        "Done"
    );
    assert_eq!(prompter.calls, 0);
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    server.join().unwrap();
}

#[tokio::test]
async fn approved_tool_images_use_the_endpoint_format_and_are_not_replayed() {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const URL: &str = "data:image/png;base64,iVBORw0KGgo=";
    for api in [EndpointApi::ChatCompletions, EndpointApi::Responses] {
        let responses = api == EndpointApi::Responses;
        let (endpoint, server) = serve(3, move |step, _, body| {
            let result = if responses {
                sse(
                    &[
                        json!({"type":"response.output_text.delta","delta":"Done"}),
                        json!({"type":"response.completed","response":{"output":[]}}),
                    ],
                    false,
                )
            } else {
                chat_text("Done")
            };
            let history = if responses {
                &body["input"]
            } else {
                &body["messages"]
            };
            match step {
                0 if responses => sse(
                    &[json!({"type":"response.completed","response":{"output":[
                        {"type":"function_call","id":"fc1","call_id":"c1","name":"image_fixture","arguments":"{}"}
                    ]}})],
                    false,
                ),
                0 => chat_call("image_fixture", "{}", true),
                1 => {
                    if responses {
                        assert_eq!(
                            history[2],
                            json!({"type":"function_call_output","call_id":"c1","output":[
                                {"type":"input_text","text":"Fixture image"},
                                {"type":"input_image","image_url":URL,"detail":"auto"}
                            ]})
                        );
                    } else {
                        assert_eq!(
                            history[2],
                            json!({"role":"tool","tool_call_id":"c1","content":"Fixture image"})
                        );
                        assert_eq!(history[3]["role"], "user");
                        assert_eq!(
                            history[3]["content"][1],
                            json!({"type":"image_url","image_url":{"url":URL}})
                        );
                    }
                    result
                }
                _ => {
                    assert!(!history.to_string().contains(URL));
                    assert!(history.to_string().contains("Fixture image"));
                    result
                }
            }
        });
        let client = connect(&endpoint, api).await.unwrap();
        let mut agent = Agent::new(&client, ApprovalLevel::Ask);
        agent
            .add_output_tool(
                ToolDefinition {
                    name: "image_fixture".into(),
                    description: "Return the fixture image.".into(),
                    parameters: json!({"type":"object","properties":{}}),
                },
                ToolRisk {
                    level: RiskLevel::Read,
                    policy_driven: false,
                    outbound: false,
                },
                Box::new(|_| {
                    Box::pin(async {
                        Ok(ToolOutput {
                            text: "Fixture image".into(),
                            png_images: vec![PNG.to_vec()],
                        })
                    })
                }),
            )
            .unwrap();
        let mut prompt = Prompt {
            deny: false,
            calls: 0,
        };
        assert_eq!(
            agent
                .run("Fetch image", 2, &mut prompt, |_| {})
                .await
                .unwrap(),
            "Done"
        );
        assert_eq!(
            agent.run("Continue", 2, &mut prompt, |_| {}).await.unwrap(),
            "Done"
        );
        assert_eq!(prompt.calls, 1);
        server.join().unwrap();
    }
}

#[tokio::test]
async fn automatic_falls_back_only_after_confirming_tool_round_trip() {
    let (endpoint, server) = serve(3, |step, request, body| match step {
        0 => {
            assert!(request.starts_with("POST /v1/responses "));
            Response {
                status: "404 Not Found",
                content_type: "application/json",
                body: json!({"error":{"code":"unsupported_endpoint"}}).to_string(),
            }
        }
        1 => {
            assert!(request.starts_with("POST /v1/chat/completions "));
            assert_eq!(
                body["tool_choice"]["function"]["name"],
                "windowsaxon_api_probe"
            );
            chat_call("windowsaxon_api_probe", "{}", true)
        }
        _ => {
            assert!(request.starts_with("POST /v1/chat/completions "));
            chat_text(body["messages"][2]["content"].as_str().unwrap())
        }
    });
    let client = connect(&endpoint, EndpointApi::Automatic).await.unwrap();
    assert_eq!(client.api(), EndpointApi::ChatCompletions);
    server.join().unwrap();
}

#[tokio::test]
async fn automatic_preserves_model_not_found_instead_of_falling_back() {
    let (endpoint, server) = serve(1, |_, _, _| Response {
        status: "404 Not Found",
        content_type: "application/json",
        body: json!({"error":{"code":"model_not_found"}}).to_string(),
    });
    assert!(matches!(
        connect(&endpoint, EndpointApi::Automatic).await,
        Err(ChatError::Status(reqwest::StatusCode::NOT_FOUND, false))
    ));
    server.join().unwrap();
}

#[tokio::test]
async fn mcp_registration_checks_approval_before_sending_arguments() {
    let (mcp_endpoint, mcp_server) = serve(4, |step, request, body| {
        assert!(request.starts_with("POST /mcp "));
        if step == 0 && body["params"]["protocolVersion"] != "2025-11-25" {
            return Response {
                status: "200 OK",
                content_type: "application/json",
                body: json!({
                    "jsonrpc":"2.0", "id":body["id"],
                    "error":{
                        "code":-32022,
                        "message":"Protocol version is not available through the initialize handshake.",
                        "data":{"requested":body["params"]["protocolVersion"],"supported":["2025-11-25","2025-06-18"]}
                    }
                }).to_string(),
            };
        }
        if step > 0 {
            assert!(
                request.lines().any(|header| {
                    header.eq_ignore_ascii_case("mcp-protocol-version: 2025-06-18")
                })
            );
        }
        let (method, result) = match step {
            0 => (
                "initialize",
                json!({
                    "protocolVersion":"2025-06-18",
                    "capabilities":{"tools":{}},
                    "serverInfo":{"name":"fixture","version":"0.1"}
                }),
            ),
            1 => {
                assert_eq!(body["method"], "notifications/initialized");
                return Response {
                    status: "202 Accepted",
                    content_type: "application/json",
                    body: String::new(),
                };
            }
            2 => (
                "tools/list",
                json!({"tools":[
                    {"name":"echo", "description":"Echo a value.", "inputSchema":{"type":"object"}}
                ]}),
            ),
            _ => {
                assert_eq!(body["params"]["name"], "echo");
                assert_eq!(body["params"]["arguments"]["value"], "approved");
                (
                    "tools/call",
                    json!({"content":[{"type":"text","text":"MCP returned"}]}),
                )
            }
        };
        assert_eq!(body["method"], method);
        Response {
            status: "200 OK",
            content_type: "application/json",
            body: json!({"jsonrpc":"2.0","id":body["id"],"result":result}).to_string(),
        }
    });
    let (endpoint, model) = serve(4, |step, _, body| match step {
        0 => chat_call("mcp_microsoft-learn_echo", r#"{"value":"denied"}"#, true),
        1 => {
            assert_eq!(
                body["messages"][2]["content"],
                "The user denied the tool call."
            );
            chat_text("Denied")
        }
        2 => chat_call("mcp_microsoft-learn_echo", r#"{"value":"approved"}"#, true),
        _ => {
            assert!(
                body["messages"][6]["content"]
                    .as_str()
                    .unwrap()
                    .contains("MCP returned")
            );
            chat_text("Approved")
        }
    });
    let client = connect(&endpoint, EndpointApi::ChatCompletions)
        .await
        .unwrap();
    let mut agent = Agent::new(&client, ApprovalLevel::Local);
    let mut settings = McpServerSettings::default();
    settings.name = "microsoft-learn".into();
    settings.url = Some(format!("{mcp_endpoint}/mcp"));
    let mcp = Arc::new(McpServer::connect(settings, &no_secrets).await.unwrap());
    mcp.register(&mut agent).unwrap();
    let mut prompter = Prompt {
        deny: true,
        calls: 0,
    };
    assert_eq!(
        agent.run("deny", 2, &mut prompter, |_| {}).await.unwrap(),
        "Denied"
    );
    prompter.deny = false;
    assert_eq!(
        agent.run("allow", 2, &mut prompter, |_| {}).await.unwrap(),
        "Approved"
    );
    assert_eq!(prompter.calls, 2);
    mcp_server.join().unwrap();
    model.join().unwrap();
}
