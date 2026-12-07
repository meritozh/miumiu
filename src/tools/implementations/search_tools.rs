use miumiu_core::profiles::{FeatureId, NETWORK_WEB};

use futures::StreamExt;
use miumiu_contracts::tool::{
    NativeHandler as ToolHandler, NativeTool as Tool, Stopped, ToolEffectContract,
};
use reqwest::{header, StatusCode, Url};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_MAX_BYTES: usize = 512 * 1024;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_SEARCH_RESULTS: usize = 8;

#[derive(Default)]
struct SafeHttpClient {
    origins: Option<std::collections::BTreeSet<String>>,
}

impl SafeHttpClient {
    fn authorize(&self, url: &Url) -> anyhow::Result<()> {
        let origin = web_origin(url)?;
        if let Some(origins) = &self.origins {
            anyhow::ensure!(
                origins.contains(&origin),
                "URL origin is outside the work mandate"
            );
        }
        Ok(())
    }
    async fn get_text(&self, url: Url, max_bytes: usize) -> anyhow::Result<FetchedText> {
        self.get_text_using(url, max_bytes, |url| async move {
            resolve_public_address(&url).await
        })
        .await
    }
    async fn get_text_using<F, Fut>(
        &self,
        mut url: Url,
        max_bytes: usize,
        resolve: F,
    ) -> anyhow::Result<FetchedText>
    where
        F: Fn(Url) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<(String, std::net::SocketAddr)>>,
    {
        for _ in 0..=MAX_REDIRECTS {
            self.authorize(&url)?;
            let (host, address) = resolve(url.clone()).await?;
            let client = reqwest::Client::builder()
                // A system proxy could resolve the target again, bypassing our pin.
                .no_proxy()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .resolve(&host, address)
                .build()?;
            let response = client
                .get(url.clone())
                .header(header::USER_AGENT, "miumiu/0.1 (+local personal agent)")
                .header(
                    header::ACCEPT,
                    "text/html,application/json,text/plain,application/xml;q=0.9,*/*;q=0.1",
                )
                .send()
                .await?;

            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| anyhow::anyhow!("redirect response omitted Location"))?;
                url = url.join(location)?;
                continue;
            }

            let status = response.status();
            if !status.is_success() {
                anyhow::bail!("HTTP request failed with status {status}");
            }
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            if !is_text_content_type(&content_type) {
                anyhow::bail!("unsupported response content type: {content_type}");
            }

            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            let mut truncated = false;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                let remaining = max_bytes.saturating_sub(bytes.len());
                if chunk.len() > remaining {
                    bytes.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                    break;
                }
                bytes.extend_from_slice(&chunk);
                if bytes.len() >= max_bytes {
                    truncated = true;
                    break;
                }
            }

            return Ok(FetchedText {
                url: url.to_string(),
                status,
                content_type,
                content: String::from_utf8_lossy(&bytes).into_owned(),
                truncated,
            });
        }
        anyhow::bail!("too many redirects")
    }
}

struct FetchedText {
    url: String,
    status: StatusCode,
    content_type: String,
    content: String,
    truncated: bool,
}

struct WebSearchHandler {
    http: Arc<SafeHttpClient>,
}

#[async_trait::async_trait]
impl ToolHandler for WebSearchHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let query = input["query"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing query"))?
            .trim();
        if query.is_empty() {
            anyhow::bail!("query is empty");
        }

        let mut url = Url::parse("https://html.duckduckgo.com/html/")?;
        url.query_pairs_mut().append_pair("q", query);
        let page = self.http.get_text(url, DEFAULT_MAX_BYTES).await?;
        let results = parse_duckduckgo_results(&page.content, MAX_SEARCH_RESULTS);
        Ok(serde_json::json!({
            "query": query,
            "provider": "duckduckgo",
            "url": page.url,
            "truncated": page.truncated,
            "results": results,
        }))
    }
}

struct WebFetchHandler {
    http: Arc<SafeHttpClient>,
}

#[async_trait::async_trait]
impl ToolHandler for WebFetchHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &Stopped<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let raw_url = input["url"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing url"))?
            .trim();
        let url = Url::parse(raw_url)?;
        let max_bytes = input["maxBytes"]
            .as_u64()
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_MAX_BYTES)
            .clamp(1, MAX_BYTES);
        let fetched = self.http.get_text(url, max_bytes).await?;
        Ok(serde_json::json!({
            "url": fetched.url,
            "status": fetched.status.as_u16(),
            "content_type": fetched.content_type,
            "content": fetched.content,
            "truncated": fetched.truncated,
        }))
    }
}

/// Register network-backed search and fetch tools.

fn native_search_tools() -> Vec<Tool> {
    tools_with_client(Arc::new(SafeHttpClient::default()))
}

/// Every redirect is checked against this exact origin set before DNS or I/O.
fn native_scoped_search_tools(origins: std::collections::BTreeSet<String>) -> Vec<Tool> {
    let search = origins.contains("https://html.duckduckgo.com");
    tools_with_client(Arc::new(SafeHttpClient {
        origins: Some(origins),
    }))
    .into_iter()
    .filter(|tool| search || tool.name != "web_search")
    .collect()
}

fn tools_with_client(http: Arc<SafeHttpClient>) -> Vec<Tool> {
    vec![
        Tool {
            name: "web_search".into(),
            description: "Search the public web".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "provider": { "type": "string" },
                    "results": { "type": "array" }
                },
                "required": ["query", "provider", "results"]
            }),
            feature: FeatureId::new(NETWORK_WEB).expect("static feature id is valid"),
            effect: ToolEffectContract::read_only(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(WebSearchHandler { http: http.clone() }),
        },
        Tool {
            name: "web_fetch".into(),
            description: "Fetch text from a public HTTP or HTTPS URL".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "maxBytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_BYTES
                    }
                },
                "required": ["url"],
            }),
            output_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "status": { "type": "integer" },
                    "content_type": { "type": ["string", "null"] },
                    "content": { "type": "string" },
                    "truncated": { "type": "boolean" }
                },
                "required": ["url", "status", "content_type", "content", "truncated"]
            }),
            feature: FeatureId::new(NETWORK_WEB).expect("static feature id is valid"),
            effect: ToolEffectContract::read_only(),
            memory_exposure: miumiu_contracts::tool::MemoryExposureContract::none(),
            handler: Arc::new(WebFetchHandler { http }),
        },
    ]
}

/// Shared by work admission and every outbound hop. Keep the URL handed to
/// reqwest identical to the host used for DNS pinning. Reject trailing dots
/// rather than granting a second spelling of an authorized origin.
pub fn web_origin(url: &Url) -> anyhow::Result<String> {
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "only http and https URLs are supported"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "URLs containing credentials are not supported"
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL is missing a host"))?;
    anyhow::ensure!(
        !host.ends_with('.'),
        "trailing dot in web hostname is not supported"
    );
    Ok(url.origin().ascii_serialization())
}

async fn resolve_public_address(url: &Url) -> anyhow::Result<(String, SocketAddr)> {
    web_origin(url)?;
    let host = url
        .host_str()
        .expect("web_origin requires a host")
        .to_owned();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        anyhow::bail!("local network URLs are not allowed");
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("URL is missing a port"))?;
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        if !is_public_ip(ip) {
            anyhow::bail!("local or reserved network addresses are not allowed");
        }
        return Ok((host, SocketAddr::new(ip, port)));
    }
    let addresses = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("DNS lookup timed out"))??
    .collect::<Vec<_>>();
    if addresses.is_empty() {
        anyhow::bail!("DNS lookup returned no addresses");
    }
    if addresses
        .iter()
        .any(|address| !is_public_ip(address.ip()) && !is_fake_dns_ip(address.ip()))
    {
        anyhow::bail!("local or reserved network addresses are not allowed");
    }
    Ok((host, addresses[0]))
}

// Several macOS proxy clients use RFC 2544's benchmarking range for fake-DNS
// answers. Accept it only after resolving a hostname; direct URLs to the range
// are rejected above.
fn is_fake_dns_ip(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(ip) if {
        let [a, b, _, _] = ip.octets();
        a == 198 && (18..=19).contains(&b)
    })
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0)
        || (a == 192 && b == 168)
        || (a == 198 && (18..=19).contains(&b))
        || a >= 224)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(ipv4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(ipv4);
    }
    let segments = ip.segments();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] == 0x2001 && segments[1] == 0x0db8))
}

fn is_text_content_type(content_type: &str) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("javascript")
        || content_type.contains("x-www-form-urlencoded")
}

fn parse_duckduckgo_results(html: &str, limit: usize) -> Vec<serde_json::Value> {
    let mut results = Vec::new();
    let mut remaining = html;
    while results.len() < limit {
        let Some(class_index) = remaining.find("result__a") else {
            break;
        };
        let before_class = &remaining[..class_index];
        let Some(anchor_start) = before_class.rfind("<a") else {
            remaining = &remaining[class_index + "result__a".len()..];
            continue;
        };
        let anchor = &remaining[anchor_start..];
        let Some(tag_end) = anchor.find('>') else {
            break;
        };
        let Some(close) = anchor[tag_end + 1..].find("</a>") else {
            break;
        };
        let tag = &anchor[..=tag_end];
        let title_html = &anchor[tag_end + 1..tag_end + 1 + close];
        let Some(href) = attribute_value(tag, "href") else {
            remaining = &anchor[tag_end + 1 + close + 4..];
            continue;
        };
        let url = duckduckgo_target_url(&href);
        let title = decode_html_text(title_html);
        if !url.is_empty() && !title.is_empty() {
            results.push(serde_json::json!({
                "title": title,
                "url": url,
            }));
        }
        remaining = &anchor[tag_end + 1 + close + 4..];
    }
    results
}

fn attribute_value(tag: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let marker = format!("{name}={quote}");
        let Some(start) = tag.find(&marker).map(|index| index + marker.len()) else {
            continue;
        };
        let Some(end) = tag[start..].find(quote).map(|index| index + start) else {
            continue;
        };
        return Some(decode_html_entities(&tag[start..end]));
    }
    None
}

fn duckduckgo_target_url(href: &str) -> String {
    let absolute = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_string()
    };
    let Ok(url) = Url::parse(&absolute) else {
        return absolute;
    };
    url.query_pairs()
        .find(|(key, _)| key == "uddg")
        .map(|(_, value)| value.into_owned())
        .unwrap_or(absolute)
}

fn decode_html_text(html: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    decode_html_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_html_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_origins_reject_redirect_destinations_and_search_is_explicit() {
        let client = SafeHttpClient {
            origins: Some(["https://example.com".into()].into_iter().collect()),
        };
        let initial = Url::parse("https://example.com/start").unwrap();
        assert!(client.authorize(&initial).is_ok());
        for location in [
            "https://other.example/path",
            "//other.example/path",
            "http://example.com/path",
            "https://example.com:444/path",
        ] {
            assert!(client.authorize(&initial.join(location).unwrap()).is_err());
        }
        assert!(client.authorize(&initial.join("/next").unwrap()).is_ok());
        let tools = scoped_search_tools(["https://example.com".into()].into_iter().collect());
        assert!(tools.iter().all(|t| t.name != "web_search"));
        assert!(
            scoped_search_tools(["https://html.duckduckgo.com".into()].into_iter().collect())
                .iter()
                .any(|t| t.name == "web_search")
        );
    }

    #[tokio::test]
    async fn fetch_connects_only_to_the_pinned_peer_on_each_redirect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for dotted in [false, true] {
            let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let a = first.local_addr().unwrap();
            let b = second.local_addr().unwrap();
            let name = if dotted {
                "second.invalid."
            } else {
                "second.invalid"
            };
            let target = format!("http://{name}:{}/end", b.port());
            let one = tokio::spawn(async move {
                let (mut socket, _) = first.accept().await.unwrap();
                let mut buf = [0; 2048];
                socket.read(&mut buf).await.unwrap();
                socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            });
            let two = tokio::spawn(async move {
                let (mut socket, _) = second.accept().await.unwrap();
                let mut buf = [0; 2048];
                socket.read(&mut buf).await.unwrap();
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\npinned",
                    )
                    .await
                    .unwrap();
            });
            let calls = AtomicUsize::new(0);
            let url = Url::parse(&format!("http://first.invalid:{}/start", a.port())).unwrap();
            let result = SafeHttpClient::default()
                .get_text_using(url, 100, |url| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let host = url.host_str().unwrap().to_owned();
                    let addr = if host == "first.invalid" { a } else { b };
                    std::future::ready(Ok((host, addr)))
                })
                .await;
            one.await.unwrap();
            if dotted {
                assert!(result.err().unwrap().to_string().contains("trailing dot"));
                two.abort();
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            } else {
                assert_eq!(result.unwrap().content, "pinned");
                two.await.unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 2);
            }
        }
    }

    #[tokio::test]
    async fn dotted_origin_is_rejected_on_initial_and_redirect_hops_before_dns() {
        for scheme in ["http", "https"] {
            let base = Url::parse(&format!("{scheme}://fixture.invalid/start")).unwrap();
            let dotted = base.join("//fixture.invalid./next").unwrap();
            let listed = SafeHttpClient {
                origins: Some(
                    [
                        base.origin().ascii_serialization(),
                        dotted.origin().ascii_serialization(),
                    ]
                    .into_iter()
                    .collect(),
                ),
            };
            for http in [SafeHttpClient::default(), listed] {
                assert!(http.authorize(&base).is_ok());
                assert!(http
                    .authorize(&dotted)
                    .unwrap_err()
                    .to_string()
                    .contains("trailing dot"));
                assert!(http
                    .get_text(dotted.clone(), 100)
                    .await
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("trailing dot"));
            }
        }
    }

    #[test]
    fn blocks_private_and_reserved_addresses() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(is_fake_dns_ip("198.18.1.59".parse().unwrap()));
        assert!(!is_fake_dns_ip("198.20.1.59".parse().unwrap()));
    }

    #[tokio::test]
    async fn fake_dns_range_is_still_blocked_as_a_direct_url() {
        let url = Url::parse("http://198.18.1.59/").unwrap();
        assert!(resolve_public_address(&url).await.is_err());
    }

    #[test]
    fn parses_duckduckgo_result_links() {
        let html = r#"
            <a rel="nofollow" class="result__a"
               href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdocs&amp;x=1">
               Example <b>Docs</b>
            </a>
        "#;
        let results = parse_duckduckgo_results(html, 8);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"], "Example Docs");
        assert_eq!(results[0]["url"], "https://example.com/docs");
    }
}


pub fn register_search_tools(
    registry: &crate::tools::registry::ToolRegistry,
    scope: crate::features::FeatureScopeId,
) -> anyhow::Result<Vec<crate::tools::registry::ToolRegistration>> {
    search_tools()
        .into_iter()
        .map(|tool| registry.register_scoped(scope, tool))
        .collect()
}

pub fn search_tools() -> Vec<crate::tools::types::Tool> {
    native_search_tools()
        .into_iter()
        .map(crate::tools::native::bind)
        .collect()
}

pub(crate) fn scoped_search_tools(origins: std::collections::BTreeSet<String>) -> Vec<crate::tools::types::Tool> {
    native_scoped_search_tools(origins)
        .into_iter()
        .map(crate::tools::native::bind)
        .collect()
}
