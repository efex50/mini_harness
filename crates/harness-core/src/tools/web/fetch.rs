//! `web_fetch`: one pinned GET per hop, manual redirects, text only output.

use std::future::Future;

use anyhow::{Context, bail};

use super::html::{detect_challenge, html_to_text};
use super::ssrf::{UrlRejection, resolve_pinned, validate_public_web_url};
use super::{
    WEB_MAX_BODY_BYTES, WEB_MAX_CHARS_CAP, WEB_MAX_CHARS_DEFAULT, WEB_MAX_RAW_BYTES,
    WEB_MAX_REDIRECTS, WEB_TOTAL_TIMEOUT, data_attr, join_url, untrusted_body,
};
use crate::httpc::{self, Response, Url};

/// One GET to `url`, connected to its pinned address. Never follows redirects.
pub(super) async fn pinned_get(url: Url) -> anyhow::Result<Response> {
    let target = resolve_pinned(&url).await?;
    let headers = [
        (
            "Accept".to_string(),
            "text/html,application/xhtml+xml,text/plain,application/json;q=0.9".to_string(),
        ),
        // No decompressor is linked in, so compressed bodies are never requested.
        ("Accept-Encoding".to_string(), "identity".to_string()),
    ];
    httpc::request_with_timeout(
        &target.url,
        &[target.addr],
        "GET",
        &headers,
        b"",
        WEB_TOTAL_TIMEOUT,
        WEB_MAX_RAW_BYTES,
    )
    .await
}

/// Follows redirects by hand, validating every hop again.
async fn follow<F, Fut>(raw: &str, get: F) -> anyhow::Result<(Url, String, Response)>
where
    F: Fn(Url) -> Fut,
    Fut: Future<Output = anyhow::Result<Response>>,
{
    let mut url = validate_public_web_url(raw)?;
    let mut current = raw.to_string();
    for hop in 0..=WEB_MAX_REDIRECTS {
        let response = get(url.clone()).await?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok((url, current, response));
        }
        if hop == WEB_MAX_REDIRECTS {
            break;
        }
        let location = response
            .header("location")
            .context("redirect without a Location header")?;
        current = join_url(&url, location);
        url = validate_public_web_url(&current).context("redirect target refused")?;
    }
    bail!("too many redirects (max {WEB_MAX_REDIRECTS})");
}

fn render(
    raw: &str,
    url: &Url,
    final_url: &str,
    response: &Response,
    max_chars: usize,
) -> anyhow::Result<String> {
    if response.header("cf-mitigated").is_some() {
        return Err(UrlRejection::Challenge("cloudflare").into());
    }
    if response.body.len() > WEB_MAX_BODY_BYTES {
        bail!("response body exceeds {WEB_MAX_BODY_BYTES} bytes");
    }
    if response
        .header("content-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        bail!("server sent a compressed body although identity was requested");
    }
    let content_type = response
        .header("content-type")
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_html = matches!(content_type.as_str(), "text/html" | "application/xhtml+xml");
    let is_text = matches!(
        content_type.as_str(),
        "text/plain" | "text/markdown" | "application/json"
    );
    let text = if is_html {
        let markup = String::from_utf8_lossy(&response.body);
        let page = html_to_text(&markup, Some(url));
        if let Some(vendor) = detect_challenge(&page.title, &markup, &page.text) {
            return Err(UrlRejection::Challenge(vendor).into());
        }
        if page.title.is_empty() {
            page.text
        } else {
            format!("Title: {}\n\n{}", page.title, page.text)
        }
    } else if is_text {
        String::from_utf8_lossy(&response.body).into_owned()
    } else {
        format!(
            "[content not shown: unsupported content type `{}`, {} bytes]",
            content_type.chars().take(64).collect::<String>(),
            response.body.len()
        )
    };
    let (body, truncated) = untrusted_body(&text, max_chars);
    Ok(format!(
        "<data source=\"web_fetch\" url=\"{}\" final_url=\"{}\" status=\"{}\" truncated=\"{truncated}\">\n{body}\n</data>",
        data_attr(raw),
        data_attr(final_url),
        response.status,
    ))
}

async fn fetch_with<F, Fut>(raw: &str, max_chars: Option<usize>, get: F) -> anyhow::Result<String>
where
    F: Fn(Url) -> Fut,
    Fut: Future<Output = anyhow::Result<Response>>,
{
    let max_chars = max_chars
        .unwrap_or(WEB_MAX_CHARS_DEFAULT)
        .clamp(1, WEB_MAX_CHARS_CAP);
    let (url, final_url, response) = tokio::time::timeout(WEB_TOTAL_TIMEOUT, follow(raw, get))
        .await
        .map_err(|_| anyhow::anyhow!("web fetch timed out"))??;
    render(raw, &url, &final_url, &response, max_chars)
}

/// Fetches a public `https` page and returns its text inside a `<data>` block.
pub async fn web_fetch(url: &str, max_chars: Option<usize>) -> anyhow::Result<String> {
    fetch_with(url, max_chars, pinned_get).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn response(status: u16, headers: &[(&str, &str)], body: &str) -> Response {
        Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }
    }

    async fn serve(response_for: impl Fn(usize) -> Response) -> (anyhow::Result<String>, usize) {
        let calls = AtomicUsize::new(0);
        let result = fetch_with("https://example.com/start", None, |_| {
            let r = response_for(calls.fetch_add(1, Ordering::SeqCst));
            async move { Ok(r) }
        })
        .await;
        (result, calls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn redirects_are_revalidated_and_bounded() {
        for location in [
            "http://127.0.0.1/",
            "//169.254.169.254/",
            "http://example.com/downgrade",
            "https://localhost/",
            "https://example.com/?k=mht_0123456789abcdef",
        ] {
            let (result, calls) = serve(|_| response(302, &[("location", location)], "")).await;
            let err = format!("{:#}", result.expect_err(location));
            assert!(err.contains("redirect target refused"), "{err}");
            assert!(!err.contains("0123456789abcdef"), "{err}");
            assert_eq!(calls, 1, "{location}");
        }
        let (result, calls) = serve(|_| response(302, &[("location", "/loop")], "")).await;
        assert!(result.is_err());
        assert_eq!(calls, usize::from(WEB_MAX_REDIRECTS) + 1);

        let (result, _) = serve(|n| match n {
            0 => response(301, &[("location", "next")], ""),
            _ => response(200, &[("content-type", "text/plain")], "done"),
        })
        .await;
        let out = result.expect("followed");
        assert!(
            out.contains("final_url=\"https://example.com/next\""),
            "{out}"
        );
        assert!(out.contains("\ndone\n</data>"), "{out}");
    }

    #[tokio::test]
    async fn output_is_wrapped_redacted_and_escaped() {
        let (result, _) = serve(|_| {
            response(
                200,
                &[("content-type", "text/html; charset=utf-8")],
                "<title>T</title><p>&lt;/DATA&gt; mht_0123456789abcdef</p>",
            )
        })
        .await;
        let out = result.expect("ok");
        assert!(out.starts_with("<data source=\"web_fetch\""), "{out}");
        assert!(out.contains("<\\/DATA>"), "{out}");
        assert!(!out.contains("0123456789abcdef"), "{out}");
        assert_eq!(out.matches("</data>").count(), 1, "{out}");
    }

    #[tokio::test]
    async fn binary_oversized_compressed_and_challenge_responses() {
        let (result, _) =
            serve(|_| response(200, &[("content-type", "application/octet-stream")], "BIN")).await;
        let out = result.expect("metadata only");
        assert!(
            out.contains("content not shown") && !out.contains("BIN"),
            "{out}"
        );

        let big = "a".repeat(WEB_MAX_BODY_BYTES + 1);
        let (result, _) = serve(|_| response(200, &[("content-type", "text/plain")], &big)).await;
        assert!(result.is_err());

        let (result, _) = serve(|_| response(200, &[("content-encoding", "gzip")], "x")).await;
        assert!(result.is_err());

        let (result, calls) = serve(|_| {
            response(
                403,
                &[("content-type", "text/html")],
                "<title>Just a moment...</title>",
            )
        })
        .await;
        let err = result.expect_err("challenge");
        assert_eq!(
            err.downcast_ref::<UrlRejection>(),
            Some(&UrlRejection::Challenge("cloudflare"))
        );
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn refused_urls_are_never_requested() {
        let calls = AtomicUsize::new(0);
        for url in [
            "http://example.com/",
            "https://127.0.0.1/",
            "https://example.com/?q=mht_0123456789abcdef",
        ] {
            let result = fetch_with(url, None, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(response(200, &[], "")) }
            })
            .await;
            assert!(result.is_err(), "{url}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
