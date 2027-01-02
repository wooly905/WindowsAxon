use super::*;
use octopus_core::{
    approval::{ApprovalPolicy, Outcome},
    settings::ApprovalLevel,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

struct Fixture {
    origin: Url,
    requested_assets: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let requested_assets = Arc::new(AtomicUsize::new(0));
        let assets = requested_assets.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let assets = assets.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut first = String::new();
                    if reader.read_line(&mut first).await.unwrap_or_default() == 0 {
                        return;
                    }
                    let path = first.split_whitespace().nth(1).unwrap_or("/");
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or_default() == 0
                            || line == "\r\n"
                        {
                            break;
                        }
                    }
                    let (status, extra, html) = match path {
                        "/" => ("200 OK", "", r#"<title>Tool fixture</title><h1>Visible heading</h1>
                          <button onclick="this.textContent='Clicked fixture'">Click fixture</button>
                          <label for="sample">Fixture text</label>
                          <input id="sample" onkeydown="if(event.key==='Enter') document.querySelector('h1').textContent='Submitted '+this.value">
                          <label for="secret">Password input</label><input id="secret" type="password">
                          <textarea autocomplete="one-time-code" aria-label="One-time code">verification fixture secret</textarea>
                          <button style="display:none">Display hidden marker</button>
                          <p style="opacity:0">Opacity hidden marker</p>
                          <template>Template marker</template><p>Card test 4111-1111-1111-1111</p>
                          <div style="height:2200px"></div><p id="bottom">Bottom marker</p>"#.into()),
                        "/second" => ("200 OK", "", "<title>Second page</title><h1>Second page</h1>".into()),
                        "/frames" => ("200 OK", "", format!(r#"<title>Frames</title>
                            <iframe id="outer" src="http://localhost:{port}/nested"></iframe>"#)),
                        "/nested" => ("200 OK", "", format!(r#"<iframe id="inner" src="http://127.0.0.1:{port}/protected"></iframe>"#)),
                        "/protected" => ("200 OK", "", r#"<input id="secret" autocomplete="section-login one-time-code" value="unchanged">
                            <input id="ordinary" type="text">"#.into()),
                        "/same" => ("200 OK", "", r#"<iframe src="/protected"></iframe>"#.into()),
                        "/shadow" => ("200 OK", "", r#"<div id="host"></div><script>
                            const root = document.querySelector('#host').attachShadow({mode:'open'});
                            root.innerHTML='<input type=password value=unchanged>'; root.querySelector('input').focus();
                          </script>"#.into()),
                        "/closed" => ("200 OK", "", r#"<div id="host"></div><script>
                            const root = document.querySelector('#host').attachShadow({mode:'closed'});
                            root.innerHTML='<input type=password value=unchanged>'; root.querySelector('input').focus();
                          </script>"#.into()),
                        "/article" => ("200 OK", "", r#"<h1>Public article</h1><div style="display:none">Hidden marker</div>
                          <script>document.querySelector('h1').textContent='Executed script';fetch('/asset')</script>
                          <img src="/asset"><iframe src="/asset"></iframe><style>h1 {color:red}</style>"#.into()),
                        "/search" => ("200 OK", "", r#"<ol id="b_results"><li class="b_algo">
                          <h2><a href="/article">Result title</a></h2>
                          <p>Result snippet</p>
                          </li><li class="b_algo"><h2><a href="javascript:void(0)">Unsafe destination</a></h2></li></ol>"#.into()),
                        "/captcha" => ("200 OK", "", "<div class=h-captcha>CAPTCHA</div>".into()),
                        "/signin-form" => ("200 OK", "", "<form><input type=password></form>".into()),
                        "/redirect" => ("302 Found", "Location: /article\r\n", String::new()),
                        "/private" => ("302 Found", "Location: http://169.254.169.254/\r\n", String::new()),
                        "/asset" => {
                            assets.fetch_add(1, Ordering::SeqCst);
                            ("200 OK", "", "External asset".into())
                        }
                        _ => ("404 Not Found", "", "Unknown".into()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{html}",
                        html.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            origin,
            requested_assets,
            server,
        }
    }

    fn url(&self, path: &str) -> String {
        self.origin.join(path).unwrap().into()
    }
}

async fn browser() -> Browser {
    Browser {
        journal: Journal::new(None),
        process: Some(BrowserProcess::headless(&test_executable()).await.unwrap()),
        selected: None,
        tabs: BTreeMap::new(),
        next_tab: 0,
        review: BrowserRule::default(),
    }
}

fn test_executable() -> std::path::PathBuf {
    std::env::var_os("AXON_TEST_BROWSER")
        .map(Into::into)
        .unwrap_or_else(|| cdp::executable().unwrap().1)
}

fn get_ref(text: &str, name: &str) -> String {
    let value: Value = serde_json::from_str(text).unwrap();
    let rows = value["Elements"].as_array().unwrap();
    rows.iter().find(|row| row["Name"] == name).expect(text)["Ref"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn native_cdp_runs_all_twelve_browser_tools() {
    let fixture = Fixture::start().await;
    let mut browser = browser().await;
    let first = fixture.url("/");
    let result = browser
        .open(Open {
            url: first.clone(),
            new_tab: false,
        })
        .await
        .unwrap();
    assert_eq!(result, format!("Opened {first}: Tool fixture."));
    let snapshot = browser.snapshot(NoArgs {}).await.unwrap();
    assert!(snapshot.contains("Visible heading"));
    assert!(!snapshot.contains("hidden marker"));
    let clicked = get_ref(&snapshot, "Click fixture");
    let secret = get_ref(&snapshot, "Password input");
    assert!(
        browser
            .fill(Type {
                reference: secret,
                text: "guarded".into(),
                submit: false
            })
            .await
            .unwrap_err()
            .contains(PROTECTED)
    );
    assert!(
        browser
            .click(Reference { reference: clicked })
            .await
            .unwrap()
            .starts_with("Clicked")
    );
    let found = browser
        .find(Find {
            text: "fixture text".into(),
        })
        .await
        .unwrap();
    assert!(
        browser
            .read(Read {
                reference: Some(get_ref(&snapshot, "Fixture text"))
            })
            .await
            .unwrap_err()
            .contains(EXPIRED)
    );
    let field = get_ref(&found, "Fixture text");
    assert_eq!(
        browser
            .fill(Type {
                reference: field.clone(),
                text: "example".into(),
                submit: true
            })
            .await
            .unwrap(),
        "Text verified; Enter was pressed. Verify the resulting page."
    );
    let read = mask(&browser.read(Read { reference: None }).await.unwrap());
    assert!(
        read.contains("Submitted example") && read.contains("Clicked fixture"),
        "{read}"
    );
    assert!(read.contains("[card number removed]") && !read.contains("4111"));
    assert!(
        !read.contains("hidden marker")
            && !read.contains("Template marker")
            && !read.contains("verification fixture secret")
    );
    assert_eq!(
        browser
            .scroll(Scroll {
                direction: "down".into()
            })
            .await
            .unwrap(),
        "Scrolled."
    );
    assert_eq!(
        browser.press(Press { key: "End".into() }).await.unwrap(),
        "Key sent. Verify the resulting page."
    );
    let second = fixture.url("/second");
    browser
        .open(Open {
            url: second.clone(),
            new_tab: false,
        })
        .await
        .unwrap();
    assert_eq!(browser.back(NoArgs {}).await.unwrap(), first);
    browser
        .open(Open {
            url: second.clone(),
            new_tab: true,
        })
        .await
        .unwrap();
    let tabs: Value = serde_json::from_str(&browser.tabs(NoArgs {}).await.unwrap()).unwrap();
    let tab = tabs
        .as_array()
        .unwrap()
        .iter()
        .find(|tab| tab["Url"] == first)
        .unwrap();
    assert_eq!(
        browser
            .select(Select {
                id: tab["Id"].as_u64().unwrap() as u32
            })
            .await
            .unwrap(),
        first
    );
    assert_eq!(browser.close(NoArgs {}).await.unwrap(), "Tab closed.");
    let tabs: Value = serde_json::from_str(&browser.tabs(NoArgs {}).await.unwrap()).unwrap();
    assert_eq!(tabs.as_array().unwrap().len(), 1);
    assert_eq!(tabs[0]["Url"], second);
    browser.process.as_mut().unwrap().close_owned().await;
}

async fn focus_frame(cdp: &mut Cdp, root: &str, path: &[&str], field: &str) -> (String, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match try_focus_frame(cdp, root, path, field).await {
            Ok(result) => return result,
            Err(failure) if Instant::now() >= deadline => {
                panic!("Fixture frame {path:?}: {failure}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

async fn try_focus_frame(
    cdp: &mut Cdp,
    root: &str,
    path: &[&str],
    field: &str,
) -> Result<(String, String), String> {
    let mut session = root.to_owned();
    let mut frame = cdp.top_frame(&session).await?;
    let mut parents = vec![session.clone()];
    for selector in path {
        let node = cdp
            .evaluate(
                &session,
                &frame,
                &format!("document.querySelector({})", json!(selector)),
                false,
            )
            .await?;
        let node = cdp
            .call(
                Some(&session),
                "DOM.describeNode",
                json!({"objectId":node["objectId"]}),
            )
            .await?;
        frame = id(&node["node"], "frameId")?;
        session = cdp.frame_session(&parents, &frame).await?;
        if !parents.contains(&session) {
            parents.push(session.clone());
        }
    }
    let value = cdp
        .evaluate(
            &session,
            &frame,
            &format!(
                "document.querySelector({}).focus();document.activeElement.id",
                json!(field)
            ),
            true,
        )
        .await?;
    if value != field.trim_start_matches('#') {
        return Err("The fixture control has no focus.".into());
    }
    Ok((session, frame))
}

#[tokio::test]
async fn focus_guard_handles_nested_cross_origin_frames_and_shadow_roots() {
    let fixture = Fixture::start().await;
    let mut browser = browser().await;
    for (route, frames) in [
        ("/frames", vec!["#outer", "#inner"]),
        ("/same", vec!["iframe"]),
    ] {
        browser
            .open(Open {
                url: fixture.url(route),
                new_tab: false,
            })
            .await
            .unwrap();
        let profile = browser.process.as_ref().unwrap().profile_path().to_owned();
        let mut observer = BrowserProcess::visible(&test_executable(), &profile)
            .await
            .unwrap();
        let target = browser.current().await.unwrap().target;
        let root = observer.cdp.attach(&target).await.unwrap();
        let (session, frame) = focus_frame(&mut observer.cdp, &root, &frames, "#secret").await;
        let failure = browser.press(Press { key: "X".into() }).await.unwrap_err();
        assert!(failure.contains(PROTECTED), "{failure}");
        let old = observer
            .cdp
            .evaluate(&session, &frame, "document.activeElement.value", true)
            .await
            .unwrap();
        assert_eq!(old, "unchanged");
        let (session, frame) = focus_frame(&mut observer.cdp, &root, &frames, "#ordinary").await;
        browser.press(Press { key: "A".into() }).await.unwrap();
        let actual = observer
            .cdp
            .evaluate(&session, &frame, "document.activeElement.value", true)
            .await
            .unwrap();
        assert_eq!(actual, "A");
    }
    for (route, expected) in [("/shadow", PROTECTED), ("/closed", "closed shadow root")] {
        browser
            .open(Open {
                url: fixture.url(route),
                new_tab: false,
            })
            .await
            .unwrap();
        let failure = browser.press(Press { key: "X".into() }).await.unwrap_err();
        assert!(failure.contains(expected), "{failure}");
    }
    browser.process.as_mut().unwrap().close_owned().await;
}

#[tokio::test]
async fn disconnecting_cdp_keeps_the_browser_profile_and_tabs_alive() {
    let fixture = Fixture::start().await;
    let exe = test_executable();
    let mut owner = BrowserProcess::headless(&exe).await.unwrap();
    let profile = owner.profile_path().to_owned();
    let target = {
        let mut connection = BrowserProcess::visible(&exe, &profile).await.unwrap();
        let value = connection
            .cdp
            .call(None, "Target.createTarget", json!({"url":"about:blank"}))
            .await
            .unwrap();
        let target = id(&value, "targetId").unwrap();
        let session = connection.cdp.attach(&target).await.unwrap();
        let url = fixture.url("/second");
        connection
            .cdp
            .call(Some(&session), "Page.navigate", json!({"url":url}))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if page(&mut connection.cdp, &session, "text", &[Value::Null])
                    .await
                    .is_ok_and(|text| text == "Second page")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        target
    };
    let mut connection = BrowserProcess::visible(&exe, &profile).await.unwrap();
    let session = connection.cdp.attach(&target).await.unwrap();
    assert_eq!(
        page(&mut connection.cdp, &session, "text", &[Value::Null])
            .await
            .unwrap(),
        "Second page"
    );
    owner.close_owned().await;
}

#[tokio::test]
async fn headless_research_renders_offline_and_blocks_private_redirects() {
    let fixture = Fixture::start().await;
    let exe = test_executable();
    let mut fetcher = research::Fetcher::default();
    fetcher.fixture = Some(fixture.origin.clone());
    let lookup =
        |path, search| research::lookup(&exe, fixture.origin.join(path).unwrap(), search, &fetcher);
    let article = lookup("/redirect", false).await.unwrap();
    assert_eq!(
        article,
        format!("Source: {}\nPublic article", fixture.url("/article"))
    );
    let search = lookup("/search", true).await.unwrap();
    assert_eq!(
        search,
        format!(
            "1. Result title\n{}\nResult snippet",
            fixture.url("/article")
        )
    );
    assert!(
        lookup("/captcha", false)
            .await
            .unwrap_err()
            .contains("CAPTCHA")
    );
    assert!(
        lookup("/signin-form", false)
            .await
            .unwrap_err()
            .contains("sign-in")
    );
    assert!(
        lookup("/private", false)
            .await
            .unwrap_err()
            .contains("public addresses only")
    );
    assert!(
        research::Fetcher::default()
            .fetch(fixture.origin.clone())
            .await
            .is_err()
    );
    assert_eq!(fixture.requested_assets.load(Ordering::SeqCst), 0);
    for address in [
        "127.0.0.1",
        "100.64.0.1",
        "::ffff:127.0.0.1",
        "169.254.0.1",
        "240.0.0.1",
        "::1",
        "2001:db8::1",
        "10.0.0.1",
        "fc00::1",
        "2002:7f00:1::",
    ] {
        assert!(!research::public(address.parse().unwrap()), "{address}");
    }
    assert!(research::public("1.1.1.1".parse().unwrap()));
    let private = research::Fetcher::new(&[
        "intranet.example".into(),
        "192.168.64.0/24".into(),
        "127.0.0.1".into(),
    ])
    .unwrap();
    assert!(private.allowed_private("intranet.example", "10.0.0.10".parse().unwrap()));
    assert!(private.allowed_private("by-address", "192.168.64.33".parse().unwrap()));
    assert!(!private.allowed_private("intranet.example", "169.254.0.1".parse().unwrap()));
    assert!(!private.allowed_private("127.0.0.1", "127.0.0.1".parse().unwrap()));
}

#[test]
fn browser_prompt_uses_the_current_target_and_submission_requires_approval() {
    let set = ToolSet::new(crate::ToolSettings::default());
    let mut policy = ApprovalPolicy::new(ApprovalLevel::Local, None);
    set.configure_approval(&mut policy);
    let mut review = set.browser_rule.0.lock().unwrap();
    review.url = Some("https://example.com/checkout".into());
    review
        .names
        .insert("sample".into(), "Checkout input".into());
    drop(review);
    let call = |submit| ToolCall {
        id: "test".into(),
        name: "browser_type".into(),
        arguments: json!({"reference":"sample","text":"fixture","submit":submit})
            .as_object()
            .unwrap()
            .clone(),
    };
    assert_eq!(policy.decide(&call(false)).outcome, Outcome::AutoApprove);
    let decision = policy.decide(&call(true));
    assert_eq!(decision.outcome, Outcome::Ask);
    assert!(decision.note.unwrap().contains("Element: Checkout input"));
    assert!(!decision.allow_for_conversation);
}
