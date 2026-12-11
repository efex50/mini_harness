//! `web_search` through a human configured SearXNG instance, or DuckDuckGo's HTML endpoint.
//!
//! Result URLs are only listed, never fetched.

use std::future::Future;

use anyhow::{Context, bail};
use serde_json::Value;

use super::fetch::pinned_get;
use super::html::{Token, Tokenizer, decode_entities};
use super::ssrf::{UrlRejection, contains_secret};
use super::{
    WEB_MAX_CHARS_DEFAULT, WEB_MAX_RAW_BYTES, WEB_MAX_RESULTS_CAP, WEB_TOTAL_TIMEOUT,
    percent_decode, percent_encode, untrusted_body,
};
use crate::httpc::{self, Response, Url};

/// Host environment only; never taken from tool arguments or repository config.
pub const SEARXNG_URL_ENV: &str = "MINI_HARNESS_SEARXNG_URL";
const MAX_QUERY_CHARS: usize = 500;
const DEFAULT_RESULTS: u8 = 5;
const DDG_ENDPOINT: &str = "https://html.duckduckgo.com/html/?q=";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max).collect()
}

/// Strips DuckDuckGo's `/l/?uddg=` wrapper. Ads and non-web links yield `None`.
fn unwrap_ddg_link(href: &str) -> Option<String> {
    let url = match href.split_once("uddg=") {
        Some((prefix, rest)) if prefix.contains("duckduckgo.com/l/") => {
            percent_decode(rest.split('&').next().unwrap_or(""))
        }
        _ => href.to_string(),
    };
    let ad = url.contains("duckduckgo.com/y.js");
    let web = url.starts_with("https://") || url.starts_with("http://");
    (web && !ad).then_some(url)
}

fn parse_ddg(html: &str, max: usize) -> Vec<SearchResult> {
    let mut results: Vec<SearchResult> = Vec::new();
    // (closing tag name, is title, collected text)
    let mut capture: Option<(String, bool, String)> = None;
    // Whether the last title was kept, so a skipped ad's snippet is not attached elsewhere.
    let mut open_result = false;
    let mut pending_url: Option<String> = None;
    for token in Tokenizer::new(html) {
        match token {
            Token::Open(tag) if tag.has_class("result__a") => {
                if results.len() >= max {
                    break;
                }
                open_result = false;
                pending_url = tag.attr("href").and_then(unwrap_ddg_link);
                capture = Some((tag.name, true, String::new()));
            }
            Token::Open(tag) if tag.has_class("result__snippet") => {
                capture = Some((tag.name, false, String::new()));
            }
            Token::Text(text) => {
                if let Some((_, _, buffer)) = &mut capture {
                    buffer.push_str(&decode_entities(text));
                }
            }
            Token::Close(name) => {
                let Some((_, is_title, text)) = capture.take_if(|(n, _, _)| *n == name) else {
                    continue;
                };
                if is_title {
                    if let Some(url) = pending_url.take() {
                        results.push(SearchResult {
                            title: one_line(&text, 200),
                            url,
                            snippet: String::new(),
                        });
                        open_result = true;
                    }
                } else if open_result && let Some(last) = results.last_mut() {
                    last.snippet = one_line(&text, 500);
                }
            }
            Token::Open(_) => {}
        }
    }
    results
}

fn ddg_results(response: &Response, max: usize) -> anyhow::Result<Vec<SearchResult>> {
    let challenge = || anyhow::Error::from(UrlRejection::Challenge("ddg"));
    if matches!(response.status, 202 | 403 | 429) {
        return Err(challenge());
    }
    if response.status != 200 {
        bail!("DuckDuckGo returned HTTP {}", response.status);
    }
    let html = String::from_utf8_lossy(&response.body);
    let results = parse_ddg(&html, max);
    if results.is_empty()
        && ["anomaly-modal", "/anomaly.js", "challenge-form"]
            .iter()
            .any(|m| html.contains(m))
    {
        return Err(challenge());
    }
    Ok(results)
}

fn parse_searxng(body: &[u8], max: usize) -> anyhow::Result<Vec<SearchResult>> {
    let json: Value = serde_json::from_slice(body).context("SearXNG did not return JSON")?;
    let items = json
        .get("results")
        .and_then(Value::as_array)
        .context("SearXNG response has no results array")?;
    let field = |item: &Value, key: &str, max: usize| {
        one_line(item.get(key).and_then(Value::as_str).unwrap_or(""), max)
    };
    Ok(items
        .iter()
        .map(|item| SearchResult {
            title: field(item, "title", 200),
            url: field(item, "url", 2048),
            snippet: field(item, "content", 500),
        })
        .filter(|r| r.url.starts_with("https://") || r.url.starts_with("http://"))
        .take(max)
        .collect())
}

/// `https` anywhere, or `http` on loopback only.
fn parse_searxng_base(raw: &str) -> anyhow::Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| anyhow::anyhow!("invalid {SEARXNG_URL_ENV}"))?;
    if !url.https && !matches!(url.host.as_str(), "127.0.0.1" | "::1" | "localhost") {
        bail!("{SEARXNG_URL_ENV}: plain http is only allowed for loopback");
    }
    if url.target.contains('?') {
        bail!("{SEARXNG_URL_ENV} must not contain a query string");
    }
    Ok(url)
}

/// The configured origin is the one exemption from the address rules; redirects are not
/// followed, so it cannot be used to reach anything else.
async fn searxng_get(url: Url) -> anyhow::Result<Response> {
    let addrs = url.resolve().await?;
    if !url.https && !addrs.iter().all(|a| a.ip().is_loopback()) {
        bail!("{SEARXNG_URL_ENV}: plain http is only allowed for loopback");
    }
    httpc::request_with_timeout(
        &url,
        &addrs,
        "GET",
        &[("Accept".to_string(), "application/json".to_string())],
        b"",
        WEB_TOTAL_TIMEOUT,
        WEB_MAX_RAW_BYTES,
    )
    .await
}

fn render(results: &[SearchResult]) -> String {
    let mut text = String::new();
    for (index, result) in results.iter().enumerate() {
        text.push_str(&format!(
            "{}. {}\n   {}\n   {}\n",
            index + 1,
            result.title,
            result.url,
            result.snippet
        ));
    }
    if results.is_empty() {
        text.push_str("no results\n");
    }
    let (body, _) = untrusted_body(&text, WEB_MAX_CHARS_DEFAULT);
    format!("<data source=\"web_search\">\n{body}</data>")
}

async fn search_with<S, SFut, D, DFut>(
    query: &str,
    max_results: Option<u8>,
    searxng: Option<&str>,
    searx_get: S,
    ddg_get: D,
) -> anyhow::Result<String>
where
    S: FnOnce(Url) -> SFut,
    SFut: Future<Output = anyhow::Result<Response>>,
    D: FnOnce(Url) -> DFut,
    DFut: Future<Output = anyhow::Result<Response>>,
{
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        bail!("query must have 1..={MAX_QUERY_CHARS} characters");
    }
    if contains_secret(query) {
        return Err(UrlRejection::OutboundSecret.into());
    }
    let max = usize::from(
        max_results
            .unwrap_or(DEFAULT_RESULTS)
            .clamp(1, WEB_MAX_RESULTS_CAP),
    );
    let encoded = percent_encode(query);
    let results = match searxng {
        Some(raw) => {
            let mut url = parse_searxng_base(raw)?;
            url.target = format!(
                "{}/search?q={encoded}&format=json",
                url.target.trim_end_matches('/')
            );
            let response = searx_get(url).await?;
            if response.status != 200 {
                bail!("SearXNG returned HTTP {}", response.status);
            }
            parse_searxng(&response.body, max)?
        }
        None => {
            // Built directly: a long encoded query may exceed the limit for user URLs.
            let url = Url::parse(&format!("{DDG_ENDPOINT}{encoded}"))
                .map_err(|_| anyhow::anyhow!("query is too long once encoded"))?;
            ddg_results(&ddg_get(url).await?, max)?
        }
    };
    Ok(render(&results))
}

/// Searches the web and returns titles, URLs and snippets inside a `<data>` block.
pub async fn web_search(query: &str, max_results: Option<u8>) -> anyhow::Result<String> {
    let searxng = std::env::var(SEARXNG_URL_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty());
    tokio::time::timeout(
        WEB_TOTAL_TIMEOUT,
        search_with(
            query,
            max_results,
            searxng.as_deref(),
            searxng_get,
            pinned_get,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("web search timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDG: &str = r##"<div class="results">
      <div class="result results_links">
        <h2 class="result__title"><a rel="nofollow" class="result__a"
          href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fx%3D1&amp;rut=abc">First <b>hit</b></a></h2>
        <a class="result__snippet" href="#">About <b>it</b> &amp; &lt;/data&gt;</a>
      </div>
      <div class="result result--ad">
        <a class="result__a" href="https://duckduckgo.com/y.js?ad=1">Ad</a>
        <a class="result__snippet">AD TEXT</a>
      </div>
      <div class="result"><a class="result__a" href="https://example.org/">Second</a></div>
    </div>"##;

    fn ok(status: u16, body: &str) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    async fn search(
        query: &str,
        searxng: Option<&str>,
        response: Response,
    ) -> anyhow::Result<(String, String)> {
        let seen = std::sync::Mutex::new(String::new());
        let record = |url: Url| {
            *seen.lock().unwrap_or_else(|p| p.into_inner()) =
                format!("{}:{}{}", url.host, url.port, url.target);
        };
        let (a, b) = (response.status, response.body);
        let reply = |body: Vec<u8>| Response {
            status: a,
            headers: Vec::new(),
            body,
        };
        let out = search_with(
            query,
            None,
            searxng,
            |u| {
                record(u);
                let r = reply(b.clone());
                async move { Ok(r) }
            },
            |u| {
                record(u);
                let r = reply(b.clone());
                async move { Ok(r) }
            },
        )
        .await?;
        let seen = seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
        Ok((out, seen))
    }

    #[test]
    fn ddg_results_are_parsed_and_ads_skipped() {
        let results = parse_ddg(DDG, 10);
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0].title, "First hit");
        assert_eq!(results[0].url, "https://example.com/a?x=1");
        assert_eq!(results[0].snippet, "About it & </data>");
        assert_eq!(results[1].url, "https://example.org/");
        assert_eq!(results[1].snippet, "");
        assert_eq!(parse_ddg(DDG, 1).len(), 1);
    }

    #[tokio::test]
    async fn search_wraps_results_and_reports_challenges() {
        let (out, seen) = search("a b", None, ok(200, DDG)).await.expect("ddg");
        assert_eq!(seen, "html.duckduckgo.com:443/html/?q=a%20b");
        assert!(out.starts_with("<data source=\"web_search\">"), "{out}");
        assert_eq!(out.matches("</data>").count(), 1, "{out}");

        for response in [ok(202, ""), ok(200, "<div class=\"anomaly-modal\"></div>")] {
            let err = search("q", None, response).await.expect_err("challenge");
            assert_eq!(
                err.downcast_ref::<UrlRejection>(),
                Some(&UrlRejection::Challenge("ddg"))
            );
        }
        assert!(
            search("leak mht_0123456789abcdef", None, ok(200, DDG))
                .await
                .is_err()
        );
        assert!(search("  ", None, ok(200, DDG)).await.is_err());
    }

    #[tokio::test]
    async fn searxng_is_used_when_configured() {
        let json = r#"{"results":[{"title":"T","url":"https://e.com","content":"C"},
            {"title":"bad","url":"javascript:1"}]}"#;
        let (out, seen) = search("q", Some("http://127.0.0.1:8888/"), ok(200, json))
            .await
            .expect("searxng");
        assert_eq!(seen, "127.0.0.1:8888/search?q=q&format=json");
        assert!(
            out.contains("https://e.com") && !out.contains("javascript"),
            "{out}"
        );
        assert!(
            search("q", Some("http://127.0.0.1:8888"), ok(302, ""))
                .await
                .is_err()
        );
        for bad in ["http://10.0.0.5:8888", "ftp://x", "https://s.example/?a=1"] {
            assert!(parse_searxng_base(bad).is_err(), "{bad}");
        }
        assert!(parse_searxng_base("https://searx.example/sx").is_ok());
    }
}
