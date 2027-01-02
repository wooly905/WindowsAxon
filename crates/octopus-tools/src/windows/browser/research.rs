use super::{
    cdp::{self, BrowserProcess, id},
    mask, page, web_url,
};
use crate::{OUTBOUND, ToolResult, ToolSet, error};
use ipnet::IpNet;
use reqwest::{Client, redirect::Policy};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, LazyLock},
    time::Duration,
};
use url::{Host, Url};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const BLOCKED: &str = "The site blocked automated reading. Try another address, or ask the user before opening the visible browser.";
const CAPTCHA: &str =
    "This page requires a CAPTCHA. Ask the user before opening it in the visible browser.";
const SIGN_IN: &str =
    "This page requires sign-in. Ask the user before opening it in the visible browser.";
const PUBLIC_ONLY: &str = "Web lookup permits public addresses only.";

#[derive(Deserialize, JsonSchema)]
struct Search {
    query: String,
}
#[derive(Deserialize, JsonSchema)]
struct Read {
    url: String,
}

pub(super) fn register(set: &mut ToolSet, allowed_private_hosts: &[String]) {
    let fetcher = Arc::new(Fetcher::new(allowed_private_hosts));
    let search_fetcher = fetcher.clone();
    set.add(
        "web_search",
        "Search the public web in an isolated headless browser and return up to five results.",
        OUTBOUND,
        move |args: Search| {
            let fetcher = search_fetcher.clone();
            async move {
                if args.query.trim().is_empty() {
                    return Err("Query is required.".into());
                }
                let mut url = Url::parse("https://www.bing.com/search").unwrap();
                url.query_pairs_mut().append_pair("q", args.query.trim());
                let (_, exe) = cdp::executable()?;
                lookup(
                    &exe,
                    url,
                    true,
                    fetcher
                        .as_ref()
                        .as_ref()
                        .map_err(|error| error.to_owned())?,
                )
                .await
            }
        },
    );
    set.add(
        "web_read",
        "Read visible public page text in an isolated headless browser.",
        OUTBOUND,
        move |args: Read| {
            let fetcher = fetcher.clone();
            async move {
                let url = web_url(&args.url)?;
                let (_, exe) = cdp::executable()?;
                lookup(
                    &exe,
                    url,
                    false,
                    fetcher
                        .as_ref()
                        .as_ref()
                        .map_err(|error| error.to_owned())?,
                )
                .await
            }
        },
    );
}

#[derive(Default)]
pub(super) struct Fetcher {
    hosts: HashSet<String>,
    networks: Vec<IpNet>,
    #[cfg(test)]
    pub(super) fixture: Option<Url>,
}

impl Fetcher {
    pub(super) fn new(entries: &[String]) -> Result<Self, String> {
        let mut fetcher = Self::default();
        for entry in entries
            .iter()
            .map(|entry| entry.trim())
            .filter(|entry| !entry.is_empty())
        {
            if let Ok(network) = entry.parse::<IpNet>() {
                fetcher.networks.push(network);
            } else if let Ok(address) = entry.parse::<IpAddr>() {
                fetcher.networks.push(IpNet::from(address.to_canonical()));
            } else {
                let host =
                    Host::parse(entry).map_err(|_| "Invalid Chat.AllowedPrivateHosts entry.")?;
                fetcher.hosts.insert(host.to_string());
            }
        }
        Ok(fetcher)
    }

    pub(super) fn allowed_private(&self, host: &str, address: IpAddr) -> bool {
        static ALLOWABLE: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
            [
                "10.0.0.0/8",
                "100.64.0.0/10",
                "172.16.0.0/12",
                "192.168.0.0/16",
                "fc00::/7",
            ]
            .iter()
            .map(|range| range.parse().unwrap())
            .collect()
        });
        let address = address.to_canonical();
        ALLOWABLE.iter().any(|range| range.contains(&address))
            && (self.hosts.contains(host)
                || self.networks.iter().any(|range| range.contains(&address)))
    }

    pub(super) async fn fetch(&self, mut url: Url) -> Result<(Url, String), String> {
        let mut allow_private = true;
        for _ in 0..=5 {
            if signin(&url) {
                return Err(SIGN_IN.into());
            }
            let port = url.port_or_known_default().ok_or(PUBLIC_ONLY)?;
            let host = url.host_str().ok_or(PUBLIC_ONLY)?;
            let addresses: Vec<_> = match url.host().ok_or(PUBLIC_ONLY)? {
                Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
                Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
                Host::Domain(domain) => tokio::net::lookup_host((domain, port))
                    .await
                    .map_err(error)?
                    .collect(),
            };
            #[cfg(test)]
            let local = self
                .fixture
                .as_ref()
                .is_some_and(|fixture| fixture.origin() == url.origin())
                && addresses.iter().all(|address| address.ip().is_loopback());
            #[cfg(not(test))]
            let local = false;
            let private = addresses.iter().any(|address| !public(address.ip()));
            if addresses.is_empty()
                || (!local
                    && private
                    && !(allow_private
                        && addresses.iter().all(|address| {
                            public(address.ip()) || self.allowed_private(host, address.ip())
                        })))
            {
                return Err(if self.hosts.is_empty() && self.networks.is_empty() { PUBLIC_ONLY }
                    else { "Web lookup permits public addresses and the allowed internal hosts only. A public page cannot redirect to an internal host." }.into());
            }
            allow_private = private;
            let mut client = Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .user_agent("Mozilla/5.0 (compatible; WindowsAxon/0.1)");
            if matches!(url.host(), Some(Host::Domain(_))) {
                client = client.resolve_to_addrs(host, &addresses);
            }
            let mut response = client
                .build()
                .map_err(error)?
                .get(url.clone())
                .send()
                .await
                .map_err(error)?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or("The redirect has no destination.")?;
                let next = web_url(url.join(location).map_err(error)?.as_str())?;
                #[cfg(test)]
                if !local
                    && self
                        .fixture
                        .as_ref()
                        .is_some_and(|fixture| fixture.origin() == next.origin())
                {
                    return Err(PUBLIC_ONLY.into());
                }
                url = next;
                continue;
            }
            if matches!(status, 403 | 429 | 503) {
                return Err(format!(
                    "The site returned HTTP {status} and blocked automated reading. Try another address, or ask the user before opening the visible browser."
                ));
            }
            response.error_for_status_ref().map_err(error)?;
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let kind = content_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let charset = content_type.split(';').skip(1).find_map(|param| {
                let (name, value) = param.split_once('=')?;
                if !name.trim().eq_ignore_ascii_case("charset") {
                    return None;
                }
                encoding_rs::Encoding::for_label(value.trim().trim_matches('"').as_bytes())
            });
            if !matches!(
                kind.as_str(),
                "text/html" | "text/plain" | "application/xhtml+xml"
            ) {
                return Err("Web lookup accepts HTML or plain text only.".into());
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(error)? {
                if body.len() + chunk.len() > MAX_BYTES {
                    return Err("The public page exceeds 4 MB.".into());
                }
                body.extend_from_slice(&chunk);
            }
            let text = if let Some((encoding, bom)) = encoding_rs::Encoding::for_bom(&body) {
                encoding.decode_without_bom_handling(&body[bom..]).0
            } else {
                charset
                    .unwrap_or(encoding_rs::UTF_8)
                    .decode_without_bom_handling(&body)
                    .0
            };
            let html = if kind == "text/plain" {
                format!("<pre>{}</pre>", quick_xml::escape::escape(text.as_ref()))
            } else {
                text.into_owned()
            };
            return Ok((url, html));
        }
        Err("Too many web redirects.".into())
    }
}

fn signin(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("login.microsoftonline.com" | "accounts.google.com")
    ) || url.path_segments().into_iter().flatten().any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "signin" | "sign-in" | "login" | "logon"
        )
    })
}

pub(super) fn public(ip: IpAddr) -> bool {
    static GLOBAL_V6: LazyLock<IpNet> = LazyLock::new(|| "2000::/3".parse().unwrap());
    static RESTRICTED: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
        [
            "0.0.0.0/8",
            "10.0.0.0/8",
            "100.64.0.0/10",
            "127.0.0.0/8",
            "169.254.0.0/16",
            "172.16.0.0/12",
            "192.0.0.0/24",
            "192.0.2.0/24",
            "192.88.99.0/24",
            "192.168.0.0/16",
            "198.18.0.0/15",
            "198.51.100.0/24",
            "203.0.113.0/24",
            "224.0.0.0/4",
            "240.0.0.0/4",
            "2001::/23",
            "2001:db8::/32",
            "2002::/16",
            "3fff::/20",
        ]
        .iter()
        .map(|range| range.parse().unwrap())
        .collect()
    });
    static EXCEPTIONS: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
        [
            "192.0.0.9/32",
            "192.0.0.10/32",
            "2001:1::1/128",
            "2001:1::2/128",
            "2001:1::3/128",
            "2001:3::/32",
            "2001:4:112::/48",
            "2001:20::/28",
            "2001:30::/28",
        ]
        .iter()
        .map(|range| range.parse().unwrap())
        .collect()
    });
    let ip = ip.to_canonical();
    (ip.is_ipv4() || GLOBAL_V6.contains(&ip))
        && (EXCEPTIONS.iter().any(|range| range.contains(&ip))
            || !RESTRICTED.iter().any(|range| range.contains(&ip)))
}

pub(super) async fn lookup(exe: &Path, url: Url, search: bool, fetcher: &Fetcher) -> ToolResult {
    let (source, html) = tokio::time::timeout(Duration::from_secs(30), fetcher.fetch(url))
        .await
        .map_err(|_| "Web lookup exceeded its 30-second request timeout.")??;
    let mut browser = BrowserProcess::headless(exe).await?;
    let result = render(&mut browser, source, html, search).await;
    browser.close_owned().await;
    result.map(|text| mask(&text))
}

async fn render(
    browser: &mut BrowserProcess,
    source: Url,
    html: String,
    search: bool,
) -> ToolResult {
    const POLICY: &str = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">";
    let cdp = &mut browser.cdp;
    let target = cdp
        .call(None, "Target.createTarget", json!({"url":"about:blank"}))
        .await?;
    let session = cdp.attach(&id(&target, "targetId")?).await?;
    cdp.call(Some(&session), "Network.enable", json!({}))
        .await?;
    cdp.call(
        Some(&session),
        "Network.setBypassServiceWorker",
        json!({"bypass":true}),
    )
    .await?;
    cdp.call(
        Some(&session),
        "Network.setBlockedURLs",
        json!({"urls":["*"]}),
    )
    .await?;
    cdp.call(
        Some(&session),
        "Emulation.setScriptExecutionDisabled",
        json!({"value":true}),
    )
    .await?;
    let frame = cdp.top_frame(&session).await?;
    cdp.call(
        Some(&session),
        "Page.setDocumentContent",
        json!({"frameId":frame, "html":format!("<!doctype html>{POLICY}{html}")}),
    )
    .await?;
    let block = page(cdp, &session, "researchBlock", &[]).await?;
    match block.as_str() {
        Some("captcha") => return Err(CAPTCHA.into()),
        Some("blocked") => return Err(BLOCKED.into()),
        Some("signin") => return Err(SIGN_IN.into()),
        _ => {}
    }
    if search {
        let hits = page(cdp, &session, "search", &[json!(source.as_str())]).await?;
        let mut output = Vec::new();
        for (index, hit) in hits.as_array().into_iter().flatten().take(5).enumerate() {
            let title = id(hit, "title")?;
            let url = id(hit, "url")?;
            if web_url(&url).is_err() || title.is_empty() {
                continue;
            }
            let mut item = format!("{}. {title}\n{url}", index + 1);
            if let Some(snippet) = hit["snippet"]
                .as_str()
                .filter(|snippet| !snippet.is_empty())
            {
                item.push('\n');
                item.push_str(snippet);
            }
            output.push(item);
        }
        if !output.is_empty() {
            return Ok(output.join("\n\n"));
        }
    }
    let text = page(cdp, &session, "text", &[Value::Null]).await?;
    let text = text.as_str().unwrap_or_default();
    if search {
        if text.is_empty() {
            return Ok(format!(
                "No search results on {source}. Try a more specific query."
            ));
        }
        return Ok(format!(
            "No structured results on {source}. Page text:\n{}",
            text.chars().take(1200).collect::<String>()
        ));
    }
    Ok(format!(
        "Source: {source}\n{}",
        if text.is_empty() {
            "The page has no readable text."
        } else {
            text
        }
    ))
}
