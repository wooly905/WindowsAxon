mod cdp;
mod keys;
mod research;
#[cfg(test)]
mod tests;

use self::cdp::{BrowserProcess, Cdp, id};
use super::undo::Journal;
use crate::{CHANGE, DANGER, NoArgs, READ, SENSITIVE, ToolResult, ToolSet, json_result};
use octopus_core::approval::{ApprovalRule, Decision, ToolCall};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

const PAGE: &str = include_str!("browser/page.js");
const EXPIRED: &str = "Take a new browser_snapshot; the ref is expired or unknown.";
const UNVERIFIED_FRAME: &str = "The focused browser frame could not be verified.";
const PROTECTED: &str = "Password, one-time-code, and payment fields require the user.";

#[derive(Clone, Default)]
pub(crate) struct BrowserRule(Arc<Mutex<Review>>);

#[derive(Default)]
struct Review {
    url: Option<String>,
    names: HashMap<String, String>,
}

impl ApprovalRule for BrowserRule {
    fn applies_to(&self, name: &str) -> bool {
        matches!(name, "browser_click" | "browser_type" | "browser_press")
    }

    fn decide(&self, call: &ToolCall) -> Decision {
        let review = self.0.lock().ok();
        let website = review
            .as_ref()
            .and_then(|review| review.url.as_deref())
            .unwrap_or("current browser page");
        let target = call
            .arguments
            .get("reference")
            .and_then(Value::as_str)
            .and_then(|reference| review.as_ref()?.names.get(reference))
            .map(String::as_str)
            .unwrap_or("focused browser element");
        Decision {
            note: Some(mask(&format!(
                "Website: {website}\nElement: {target}. Verify any send, submit, purchase, or deletion before allowing."
            ))),
            ..Decision::ASK
        }
    }

    fn always_asks(&self, call: &ToolCall) -> bool {
        call.name == "browser_press"
            || (call.name == "browser_type"
                && call.arguments.get("submit").and_then(Value::as_bool) == Some(true))
    }
}

#[derive(Clone)]
struct Tab {
    target: String,
    session: String,
}

struct Browser {
    journal: Journal,
    process: Option<BrowserProcess>,
    selected: Option<Tab>,
    tabs: BTreeMap<u32, String>,
    next_tab: u32,
    review: BrowserRule,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct Open {
    url: String,
    #[serde(default)]
    new_tab: bool,
}
#[derive(Deserialize, JsonSchema)]
struct Find {
    text: String,
}
#[derive(Deserialize, JsonSchema)]
struct Read {
    reference: Option<String>,
}
#[derive(Deserialize, JsonSchema)]
struct Reference {
    reference: String,
}
#[derive(Deserialize, JsonSchema)]
struct Type {
    reference: String,
    text: String,
    #[serde(default)]
    submit: bool,
}
#[derive(Deserialize, JsonSchema)]
struct Press {
    key: String,
}
#[derive(Deserialize, JsonSchema)]
struct Scroll {
    #[serde(default = "down")]
    direction: String,
}
fn down() -> String {
    "down".into()
}
#[derive(Deserialize, JsonSchema)]
struct Select {
    id: u32,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal, allowed_private_hosts: &[String]) {
    let browser = Arc::new(AsyncMutex::new(Browser {
        journal,
        process: None,
        selected: None,
        tabs: BTreeMap::new(),
        next_tab: 0,
        review: set.browser_rule.clone(),
    }));
    macro_rules! tool {
        ($name:literal, $description:literal, $risk:expr, $args:ty, $call:expr) => {{
            let browser = browser.clone();
            set.add($name, $description, $risk, move |args: $args| {
                let browser = browser.clone();
                async move {
                    let mut b = browser.lock().await;
                    let result = ($call)(&mut b, args).await;
                    b.recover_if_disconnected(&result);
                    result.map(|text| mask(&text))
                }
            });
        }};
    }
    tool!(
        "browser_open",
        "Open an HTTP or HTTPS URL in the separate visible browser profile. Use newTab for a new tab.",
        READ,
        Open,
        Browser::open
    );
    tool!(
        "browser_snapshot",
        "List up to 40 visible browser controls with fresh references.",
        SENSITIVE,
        NoArgs,
        Browser::snapshot
    );
    tool!(
        "browser_find",
        "Find visible browser controls by text and return fresh references.",
        SENSITIVE,
        Find,
        Browser::find
    );
    tool!(
        "browser_read",
        "Read visible text of the page or a selected reference.",
        SENSITIVE,
        Read,
        Browser::read
    );
    tool!(
        "browser_click",
        "Click a visible control by reference. Review changes before continuing.",
        crate::ToolRisk {
            policy_driven: true,
            ..DANGER
        },
        Reference,
        Browser::click
    );
    tool!(
        "browser_type",
        "Fill a visible text field by reference. Submitting with Enter requires approval.",
        crate::ToolRisk {
            policy_driven: true,
            ..CHANGE
        },
        Type,
        Browser::fill
    );
    tool!(
        "browser_press",
        "Press a key or shortcut in the verified focused browser element.",
        crate::ToolRisk {
            policy_driven: true,
            ..CHANGE
        },
        Press,
        Browser::press
    );
    tool!(
        "browser_scroll",
        "Scroll up or down one viewport.",
        READ,
        Scroll,
        Browser::scroll
    );
    tool!(
        "browser_back",
        "Navigate back in the current browser tab.",
        READ,
        NoArgs,
        Browser::back
    );
    tool!(
        "browser_tabs",
        "List open WindowsAxon browser tabs and their numeric IDs.",
        READ,
        NoArgs,
        Browser::tabs
    );
    tool!(
        "browser_tab_select",
        "Select a tab by its numeric ID.",
        READ,
        Select,
        Browser::select
    );
    tool!(
        "browser_close",
        "Close the current WindowsAxon browser tab.",
        READ,
        NoArgs,
        Browser::close
    );
    research::register(set, allowed_private_hosts);
}

impl Browser {
    fn cdp(&mut self) -> &mut Cdp {
        &mut self.process.as_mut().unwrap().cdp
    }

    fn recover_if_disconnected(&mut self, result: &ToolResult) {
        if result.as_ref().is_err_and(|message| {
            message == "The browser disconnected." || message.contains("Connection reset")
        }) {
            self.process = None;
            self.selected = None;
            self.tabs.clear();
            self.clear_refs();
        }
    }

    async fn connect(&mut self) -> Result<(), String> {
        if self.process.is_none() {
            let (channel, exe) = cdp::executable()?;
            let profile = crate::files::absolute(self.journal.data_folder()?)?
                .join("browser-profile")
                .join(channel);
            self.process = Some(BrowserProcess::visible(&exe, &profile).await?);
        }
        Ok(())
    }

    async fn targets(&mut self) -> Result<Vec<Value>, String> {
        let targets = self
            .cdp()
            .call(None, "Target.getTargets", json!({}))
            .await?;
        Ok(targets["targetInfos"]
            .as_array()
            .ok_or("Missing browser targets.")?
            .iter()
            .filter(|target| {
                target["type"] == "page" && target["url"].as_str().is_some_and(operable)
            })
            .cloned()
            .collect())
    }

    async fn current(&mut self) -> Result<Tab, String> {
        self.connect().await?;
        if let Some(tab) = self.selected.clone() {
            match self
                .cdp()
                .call(None, "Target.getTargetInfo", json!({"targetId":tab.target}))
                .await
            {
                Ok(_) => return Ok(tab),
                Err(failure) if failure.contains("No target") => {
                    self.selected = None;
                    self.clear_refs();
                }
                Err(failure) => return Err(failure),
            }
        }
        for target in self.targets().await? {
            match self.select_target(id(&target, "targetId")?).await {
                Err(failure) if failure.contains("No target") => continue,
                result => return result,
            }
        }
        self.new_tab().await
    }

    async fn select_target(&mut self, target: String) -> Result<Tab, String> {
        let session = self.cdp().attach(&target).await?;
        let tab = Tab { target, session };
        if let Some(previous) = self.selected.replace(tab.clone()) {
            let _ = self
                .cdp()
                .call(
                    None,
                    "Target.detachFromTarget",
                    json!({"sessionId":previous.session}),
                )
                .await;
        }
        self.clear_refs();
        Ok(tab)
    }

    async fn new_tab(&mut self) -> Result<Tab, String> {
        let response = self
            .cdp()
            .call(None, "Target.createTarget", json!({"url":"about:blank"}))
            .await?;
        self.select_target(id(&response, "targetId")?).await
    }

    fn clear_refs(&self) {
        if let Ok(mut review) = self.review.0.lock() {
            review.names.clear();
        }
    }

    fn record_review(&self, value: &Value) {
        if let Ok(mut review) = self.review.0.lock() {
            review.url = value["Url"].as_str().map(str::to_owned);
            review.names.clear();
            for row in value["Elements"].as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (row["Ref"].as_str(), row["Name"].as_str()) {
                    review.names.insert(id.into(), name.into());
                }
            }
        }
    }

    fn check_ref(&self, reference: &str) -> Result<(), String> {
        if self
            .review
            .0
            .lock()
            .is_ok_and(|review| review.names.contains_key(reference))
        {
            Ok(())
        } else {
            Err(EXPIRED.into())
        }
    }

    async fn page(&mut self, tab: &Tab, action: &str, args: &[Value]) -> Result<Value, String> {
        page(self.cdp(), &tab.session, action, args).await
    }

    async fn open(&mut self, args: Open) -> ToolResult {
        let url = web_url(&args.url)?;
        self.connect().await?;
        let tab = if args.new_tab {
            self.new_tab().await?
        } else {
            self.current().await?
        };
        self.clear_refs();
        let result = self
            .cdp()
            .call(
                Some(&tab.session),
                "Page.navigate",
                json!({"url":url.as_str()}),
            )
            .await?;
        if let Some(error) = result["errorText"].as_str() {
            return Err(format!("Browser navigation failed: {error}"));
        }
        self.wait_ready(&tab, result["loaderId"].as_str()).await?;
        self.activate(&tab).await?;
        let info = self.page(&tab, "info", &[]).await?;
        self.record_review(&info);
        Ok(format!(
            "Opened {}: {}.",
            id(&info, "Url")?,
            id(&info, "Title")?
        ))
    }

    async fn activate(&mut self, tab: &Tab) -> Result<(), String> {
        self.cdp()
            .call(
                None,
                "Target.activateTarget",
                json!({"targetId":tab.target}),
            )
            .await?;
        Ok(())
    }

    async fn wait_ready(&mut self, tab: &Tab, loader: Option<&str>) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let info = self
                .cdp()
                .call(Some(&tab.session), "Page.getFrameTree", json!({}))
                .await?;
            let frame = &info["frameTree"]["frame"];
            if loader.is_none_or(|loader| frame["loaderId"] == loader)
                && page(self.cdp(), &tab.session, "ready", &[])
                    .await
                    .is_ok_and(|ready| ready == true)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("Browser navigation timed out.".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn snapshot(&mut self, _: NoArgs) -> ToolResult {
        self.scan(Value::Null).await
    }
    async fn find(&mut self, args: Find) -> ToolResult {
        self.scan(json!(args.text)).await
    }

    async fn scan(&mut self, text: Value) -> ToolResult {
        let tab = self.current().await?;
        self.clear_refs();
        let value = self.page(&tab, "scan", &[text]).await?;
        self.record_review(&value);
        json_result(value)
    }

    async fn read(&mut self, args: Read) -> ToolResult {
        if let Some(reference) = &args.reference {
            self.check_ref(reference)?;
        }
        let tab = self.current().await?;
        let value = self.page(&tab, "text", &[json!(args.reference)]).await?;
        Ok(value.as_str().unwrap_or_default().to_owned())
    }

    async fn click(&mut self, args: Reference) -> ToolResult {
        self.check_ref(&args.reference)?;
        let tab = self.current().await?;
        self.confirm_review(&tab).await?;
        let point = self
            .page(&tab, "clickPoint", &[json!(args.reference)])
            .await?;
        for kind in ["mousePressed", "mouseReleased"] {
            self.cdp()
                .call(
                    Some(&tab.session),
                    "Input.dispatchMouseEvent",
                    json!({
                        "type":kind,"x":point["x"],"y":point["y"],"button":"left","clickCount":1
                    }),
                )
                .await?;
        }
        Ok("Clicked the selected element. Verify the resulting page before claiming the task is complete.".into())
    }

    async fn fill(&mut self, args: Type) -> ToolResult {
        self.check_ref(&args.reference)?;
        let tab = self.current().await?;
        self.confirm_review(&tab).await?;
        self.page(
            &tab,
            "fill",
            &[json!(args.reference), json!(args.text), json!(args.submit)],
        )
        .await?;
        if args.submit {
            if self
                .page(&tab, "matchesFocus", &[json!(args.reference)])
                .await?
                != true
            {
                return Err(UNVERIFIED_FRAME.into());
            }
            self.send_key(&tab, keys::parse("Enter")?).await?;
        }
        Ok(if args.submit {
            "Text verified; Enter was pressed. Verify the resulting page."
        } else {
            "Field text verified."
        }
        .into())
    }

    async fn press(&mut self, args: Press) -> ToolResult {
        let key = keys::parse(&args.key)?;
        let tab = self.current().await?;
        self.confirm_review(&tab).await?;
        self.send_key(&tab, key).await?;
        Ok("Key sent. Verify the resulting page.".into())
    }

    async fn send_key(&mut self, tab: &Tab, key: keys::Key) -> Result<(), String> {
        let cdp = self.cdp();
        verify_focus(cdp, &tab.session).await?;
        for pressed in [true, false] {
            cdp.call(
                Some(&tab.session),
                "Input.dispatchKeyEvent",
                key.event(pressed),
            )
            .await?;
        }
        Ok(())
    }

    async fn confirm_review(&mut self, tab: &Tab) -> Result<(), String> {
        let expected = self
            .review
            .0
            .lock()
            .ok()
            .and_then(|review| review.url.clone());
        let actual = self.page(tab, "info", &[]).await?;
        if expected.as_deref() != actual["Url"].as_str() || expected.is_none() {
            return Err(
                "The browser page changed. Take a new browser_snapshot before interacting.".into(),
            );
        }
        Ok(())
    }

    async fn scroll(&mut self, args: Scroll) -> ToolResult {
        let direction = match args.direction.as_str() {
            "up" => -1,
            "down" => 1,
            _ => return Err("direction must be up or down.".into()),
        };
        let tab = self.current().await?;
        self.page(&tab, "scroll", &[json!(direction)]).await?;
        Ok("Scrolled.".into())
    }

    async fn back(&mut self, _: NoArgs) -> ToolResult {
        let tab = self.current().await?;
        let history = self
            .cdp()
            .call(Some(&tab.session), "Page.getNavigationHistory", json!({}))
            .await?;
        let current = history["currentIndex"]
            .as_u64()
            .ok_or("Invalid browser history.")?;
        self.clear_refs();
        if current > 0 {
            let expected = &history["entries"][current as usize - 1];
            if !operable(expected["url"].as_str().unwrap_or_default()) {
                return Err("The previous page is outside the web browser tools.".into());
            }
            self.cdp()
                .call(
                    Some(&tab.session),
                    "Page.navigateToHistoryEntry",
                    json!({"entryId":expected["id"]}),
                )
                .await?;
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    let state = self
                        .cdp()
                        .call(Some(&tab.session), "Page.getNavigationHistory", json!({}))
                        .await?;
                    if state["currentIndex"] == current - 1 {
                        return Ok::<_, String>(());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .map_err(|_| "Browser history navigation timed out.".to_string())??;
            self.wait_ready(&tab, None).await?;
        }
        let info = self.page(&tab, "info", &[]).await?;
        self.record_review(&info);
        id(&info, "Url")
    }

    async fn tabs(&mut self, _: NoArgs) -> ToolResult {
        self.current().await?;
        let targets = self.targets().await?;
        self.tabs
            .retain(|_, target| targets.iter().any(|row| row["targetId"] == *target));
        let mut result = Vec::new();
        for row in targets {
            let target = id(&row, "targetId")?;
            let index =
                if let Some((&index, _)) = self.tabs.iter().find(|(_, value)| **value == target) {
                    index
                } else {
                    let index = self.next_tab;
                    self.next_tab += 1;
                    self.tabs.insert(index, target.clone());
                    index
                };
            result.push(json!({"Id":index,"Url":row["url"],"Selected":self.selected.as_ref().is_some_and(|tab| tab.target == target)}));
        }
        result.sort_by_key(|row| row["Id"].as_u64());
        json_result(result)
    }

    async fn select(&mut self, args: Select) -> ToolResult {
        self.current().await?;
        let target = self
            .tabs
            .get(&args.id)
            .cloned()
            .ok_or("Unknown or closed tab ID. Use browser_tabs again.")?;
        let tab = self.select_target(target).await?;
        self.activate(&tab).await?;
        let info = self.page(&tab, "info", &[]).await?;
        self.record_review(&info);
        id(&info, "Url")
    }

    async fn close(&mut self, _: NoArgs) -> ToolResult {
        let tab = self.current().await?;
        let closed = self
            .cdp()
            .call(None, "Target.closeTarget", json!({"targetId":tab.target}))
            .await?;
        if closed["success"] != true {
            return Err("The browser did not confirm tab closure.".into());
        }
        self.selected = None;
        self.tabs.retain(|_, target| *target != tab.target);
        self.clear_refs();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.targets().await.is_ok_and(|targets| {
            targets
                .iter()
                .any(|target| target["targetId"] == tab.target)
        }) {
            if Instant::now() >= deadline {
                return Err("The browser tab is still open.".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok("Tab closed.".into())
    }
}

async fn page(cdp: &mut Cdp, session: &str, action: &str, args: &[Value]) -> Result<Value, String> {
    let tree = cdp
        .call(Some(session), "Page.getFrameTree", json!({}))
        .await?;
    let frame = &tree["frameTree"]["frame"];
    if !operable(frame["url"].as_str().unwrap_or_default()) {
        return Err("The current page is outside the web browser tools.".into());
    }
    let frame_id = id(frame, "id")?;
    let args = args
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let expression = format!("(globalThis.axonBrowser || {PAGE}).{action}({args})");
    cdp.evaluate(session, &frame_id, &expression, true).await
}

async fn verify_focus(cdp: &mut Cdp, root: &str) -> Result<(), String> {
    let mut session = root.to_owned();
    let mut frame = cdp.top_frame(root).await?;
    let mut parents = vec![session.clone()];
    let mut seen = std::collections::HashSet::new();
    for _ in 0..16 {
        if !seen.insert(frame.clone()) {
            break;
        }
        let expression = format!("(globalThis.axonBrowser || {PAGE}).active()");
        let node = cdp
            .evaluate(&session, &frame, &expression, false)
            .await
            .map_err(|failure| {
                if failure.contains(PROTECTED)
                    || failure.contains("CAPTCHA")
                    || failure.contains("focused")
                {
                    failure
                } else {
                    UNVERIFIED_FRAME.into()
                }
            })?;
        let object = id(&node, "objectId").map_err(|_| UNVERIFIED_FRAME)?;
        let described = cdp
            .call(
                Some(&session),
                "DOM.describeNode",
                json!({"objectId":object,"depth":1,"pierce":true}),
            )
            .await;
        let _ = cdp
            .call(
                Some(&session),
                "Runtime.releaseObject",
                json!({"objectId":object}),
            )
            .await;
        let node = &described?["node"];
        if node["shadowRoots"]
            .as_array()
            .is_some_and(|roots| roots.iter().any(|root| root["shadowRootType"] == "closed"))
        {
            return Err("The focused browser element is inside a closed shadow root.".into());
        }
        if matches!(node["nodeName"].as_str(), Some("IFRAME" | "FRAME")) {
            frame = id(node, "frameId").map_err(|_| UNVERIFIED_FRAME)?;
            session = cdp
                .frame_session(&parents, &frame)
                .await
                .map_err(|_| UNVERIFIED_FRAME)?;
            if !parents.contains(&session) {
                parents.push(session.clone());
            }
        } else if node["nodeType"] == 1 {
            return Ok(());
        } else {
            return Err(UNVERIFIED_FRAME.into());
        }
    }
    Err(UNVERIFIED_FRAME.into())
}

fn web_url(text: &str) -> Result<Url, String> {
    Url::parse(text)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
        })
        .ok_or_else(|| "Use an http or https URL without credentials.".into())
}

fn operable(url: &str) -> bool {
    url == "about:blank" || web_url(url).is_ok()
}

fn mask(text: &str) -> String {
    static CANDIDATE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[0-9０-９]+(?:[ -][0-9０-９]+)*").unwrap());
    CANDIDATE
        .replace_all(text, |capture: &regex::Captures<'_>| {
            let candidate = &capture[0];
            let groups: Vec<_> = candidate.split([' ', '-']).collect();
            let mut offset = 0;
            let starts: Vec<_> = groups
                .iter()
                .map(|group| {
                    let start = offset;
                    offset += group.len() + 1;
                    start
                })
                .collect();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (first, start) in starts.iter().copied().enumerate() {
                let mut digits = Vec::new();
                for (group, offset) in groups[first..].iter().zip(&starts[first..]) {
                    for digit in group.chars() {
                        digits.push(if digit.is_ascii_digit() {
                            digit as u32 - '0' as u32
                        } else {
                            digit as u32 - '０' as u32
                        });
                        if digits.len() == 20 {
                            break;
                        }
                    }
                    if digits.len() > 19 {
                        break;
                    }
                    if digits.len() < 13 {
                        continue;
                    }
                    let sum: u32 = digits
                        .iter()
                        .rev()
                        .enumerate()
                        .map(|(index, digit)| {
                            let value = if index % 2 == 1 { digit * 2 } else { *digit };
                            if value > 9 { value - 9 } else { value }
                        })
                        .sum();
                    if sum % 10 == 0 {
                        let end = offset + group.len();
                        if let Some(last) = spans.last_mut()
                            && start <= last.1
                        {
                            last.1 = last.1.max(end);
                        } else {
                            spans.push((start, end));
                        }
                    }
                }
            }
            let mut value = String::new();
            let mut position = 0;
            for (start, end) in spans {
                value.push_str(&candidate[position..start]);
                value.push_str("[card number removed]");
                position = end;
            }
            value.push_str(&candidate[position..]);
            value
        })
        .into_owned()
}
