use std::io;
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::fleet::proto::read_line_capped;

pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BODY_BYTES: usize = 256 * 1024;
pub const MAX_HEADER_COUNT: usize = 64;
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub raw_target: String,
    pub path: String,
    pub query: Option<String>,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Performs a case-insensitive lookup for the first header matching `name`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Returns all header values matching `name` (case-insensitive).
    pub fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

#[derive(Debug)]
pub enum ParseError {
    Eof,
    Timeout,
    Http { status: u16, message: &'static str },
    Io(io::Error),
}

impl From<io::Error> for ParseError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Splits a request target into `(path, Option<query>)`, stripping any `#fragment`.
pub fn split_path_query(target: &str) -> (&str, Option<&str>) {
    let no_frag = target.split('#').next().unwrap_or(target);
    match no_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (no_frag, None),
    }
}

fn is_valid_token_char(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

fn has_control_or_crlf(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

async fn read_header_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    remaining_budget: &mut usize,
) -> Result<Option<String>, ParseError> {
    if *remaining_budget == 0 {
        return Err(ParseError::Http {
            status: 431,
            message: "request header fields too large",
        });
    }
    let res = tokio::time::timeout(READ_TIMEOUT, read_line_capped(reader, *remaining_budget))
        .await
        .map_err(|_| ParseError::Timeout)?;

    let line_opt = res.map_err(|err| {
        let msg = err.to_string();
        if msg.contains("exceeds maximum frame size") {
            ParseError::Http {
                status: 431,
                message: "request header fields too large",
            }
        } else {
            ParseError::Http {
                status: 400,
                message: "malformed request headers",
            }
        }
    })?;

    if let Some(ref line) = line_opt {
        let consumed = line.len().saturating_add(1);
        *remaining_budget = remaining_budget.saturating_sub(consumed);
    }
    Ok(line_opt)
}

/// Reads and strictly validates a single HTTP/1.x request from `reader`.
pub async fn read_http_request<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<HttpRequest, ParseError> {
    let mut remaining_budget = MAX_HEADER_BYTES;

    let Some(request_line) = read_header_line(reader, &mut remaining_budget).await? else {
        return Err(ParseError::Eof);
    };

    if has_control_or_crlf(&request_line) {
        return Err(ParseError::Http {
            status: 400,
            message: "invalid characters in request line",
        });
    }

    let parts: Vec<&str> = request_line.split(' ').collect();
    if parts.len() != 3 {
        return Err(ParseError::Http {
            status: 400,
            message: "malformed request line",
        });
    }

    let method = parts[0];
    let raw_target = parts[1];
    let version = parts[2];

    if method.is_empty() || !method.bytes().all(is_valid_token_char) {
        return Err(ParseError::Http {
            status: 400,
            message: "invalid HTTP method",
        });
    }
    if raw_target.is_empty()
        || !raw_target.starts_with('/')
        || raw_target.bytes().any(|b| b <= 0x20 || b >= 0x7f)
    {
        return Err(ParseError::Http {
            status: 400,
            message: "invalid request target",
        });
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ParseError::Http {
            status: 505,
            message: "HTTP version not supported",
        });
    }

    let (path, query) = split_path_query(raw_target);

    let mut headers = Vec::new();
    loop {
        let Some(line) = read_header_line(reader, &mut remaining_budget).await? else {
            return Err(ParseError::Http {
                status: 400,
                message: "unexpected EOF while reading headers",
            });
        };
        if line.is_empty() {
            break;
        }
        // Reject obs-fold (folded header lines starting with SP or HTAB).
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(ParseError::Http {
                status: 400,
                message: "obsolete header folding is rejected",
            });
        }
        if has_control_or_crlf(&line) {
            return Err(ParseError::Http {
                status: 400,
                message: "invalid characters in header",
            });
        }
        if headers.len() >= MAX_HEADER_COUNT {
            return Err(ParseError::Http {
                status: 431,
                message: "too many headers",
            });
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(ParseError::Http {
                status: 400,
                message: "malformed header line",
            });
        };
        if name.is_empty() || !name.bytes().all(is_valid_token_char) {
            return Err(ParseError::Http {
                status: 400,
                message: "invalid header name",
            });
        }
        headers.push((name.to_string(), val.trim().to_string()));
    }

    // Reject Transfer-Encoding (including chunked).
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("transfer-encoding") {
            let _ = v;
            return Err(ParseError::Http {
                status: 501,
                message: "transfer-encoding is not implemented",
            });
        }
    }

    // Parse and validate Content-Length (reject duplicates/conflicting values).
    let mut content_length: Option<usize> = None;
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("content-length") {
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::Http {
                    status: 400,
                    message: "invalid Content-Length header",
                });
            }
            let parsed = v.parse::<usize>().map_err(|_| ParseError::Http {
                status: 413,
                message: "Content-Length exceeds limit",
            })?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(ParseError::Http {
                        status: 400,
                        message: "conflicting Content-Length headers",
                    });
                }
            } else {
                content_length = Some(parsed);
            }
        }
    }

    let body = match content_length {
        Some(len) if len > MAX_BODY_BYTES => {
            return Err(ParseError::Http {
                status: 413,
                message: "request body too large",
            });
        }
        Some(len) if len > 0 => {
            let mut buf = vec![0u8; len];
            tokio::time::timeout(READ_TIMEOUT, reader.read_exact(&mut buf))
                .await
                .map_err(|_| ParseError::Timeout)?
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::UnexpectedEof {
                        ParseError::Http {
                            status: 400,
                            message: "truncated request body",
                        }
                    } else {
                        ParseError::Io(err)
                    }
                })?;
            buf
        }
        _ => Vec::new(),
    };

    Ok(HttpRequest {
        method: method.to_string(),
        raw_target: raw_target.to_string(),
        path: path.to_string(),
        query: query.map(ToString::to_string),
        version: version.to_string(),
        headers,
        body,
    })
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let k = sanitize_header_token(&name.into());
        let v = sanitize_header_value(&value.into());
        self.headers.push((k, v));
        self
    }

    pub fn body(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.body = bytes.into();
        self
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(body.into().into_bytes())
    }

    pub fn html(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .header("Content-Type", "text/html; charset=utf-8")
            .body(body.into().into_bytes())
    }

    pub fn json<T: Serialize>(status: u16, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => Self::new(status)
                .header("Content-Type", "application/json; charset=utf-8")
                .body(bytes),
            Err(err) => Self::error_json(500, &format!("serialization error: {err}")),
        }
    }

    pub fn error_json(status: u16, message: &str) -> Self {
        let payload = serde_json::json!({ "error": message });
        let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
        Self::new(status)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(bytes)
    }

    /// Serializes and writes the HTTP/1.1 response with standard security headers.
    pub async fn write_to<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> io::Result<()> {
        let reason = status_reason(self.status);
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status, reason);

        let mut has_nosniff = false;
        let mut has_referrer = false;
        let mut has_cache = false;

        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            if k.eq_ignore_ascii_case("x-content-type-options") {
                has_nosniff = true;
            } else if k.eq_ignore_ascii_case("referrer-policy") {
                has_referrer = true;
            } else if k.eq_ignore_ascii_case("cache-control") {
                has_cache = true;
            }
            out.push_str(&format!("{k}: {v}\r\n"));
        }

        if !has_nosniff {
            out.push_str("X-Content-Type-Options: nosniff\r\n");
        }
        if !has_referrer {
            out.push_str("Referrer-Policy: no-referrer\r\n");
        }
        if !has_cache {
            out.push_str("Cache-Control: no-store\r\n");
        }
        out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        out.push_str("Connection: close\r\n\r\n");

        writer.write_all(out.as_bytes()).await?;
        if !self.body.is_empty() {
            writer.write_all(&self.body).await?;
        }
        writer.flush().await
    }
}

/// Writes HTTP/1.1 SSE response headers and flushes the stream.
pub async fn write_sse_headers<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    let head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-store\r\n",
        "Connection: close\r\n",
        "X-Content-Type-Options: nosniff\r\n",
        "Referrer-Policy: no-referrer\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n"
    );
    writer.write_all(head.as_bytes()).await?;
    writer.flush().await
}

/// Formats an SSE event frame with a numeric id, properly splitting multi-line `data` across `data:` lines.
pub fn format_sse_event(id: Option<u64>, event: Option<&str>, data: &str) -> String {
    let id_str = id.map(|v| v.to_string());
    format_sse_event_str(id_str.as_deref(), event, data)
}

/// Formats an SSE event frame with a string id, properly splitting multi-line `data` across `data:` lines.
pub fn format_sse_event_str(id: Option<&str>, event: Option<&str>, data: &str) -> String {
    let mut out = String::new();
    if let Some(id_val) = id {
        let clean_id = sanitize_header_value(id_val);
        if !clean_id.is_empty() {
            out.push_str(&format!("id: {clean_id}\n"));
        }
    }
    if let Some(ev_name) = event {
        let clean = sanitize_header_value(ev_name);
        if !clean.is_empty() {
            out.push_str(&format!("event: {clean}\n"));
        }
    }
    let normalized = data.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

fn sanitize_header_token(s: &str) -> String {
    s.chars()
        .filter(|&c| c.is_ascii() && is_valid_token_char(c as u8))
        .collect()
}

fn sanitize_header_value(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

pub fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse_raw(raw: &[u8]) -> Result<HttpRequest, ParseError> {
        let mut reader = BufReader::new(raw);
        read_http_request(&mut reader).await
    }

    #[tokio::test]
    async fn parses_valid_request_and_case_insensitive_headers() {
        let raw = b"POST /api/tokens?dry=1#frag HTTP/1.1\r\nHost: 127.0.0.1:7879\r\ncontent-type: application/json\r\nX-MH-CSRF: abc123\r\nContent-Length: 13\r\n\r\n{\"name\":\"w1\"}";
        let req = parse_raw(raw).await.expect("valid request");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/tokens");
        assert_eq!(req.query.as_deref(), Some("dry=1"));
        assert_eq!(req.header("HOST"), Some("127.0.0.1:7879"));
        assert_eq!(req.header("x-mh-csrf"), Some("abc123"));
        assert_eq!(req.body, br#"{"name":"w1"}"#);
    }

    #[tokio::test]
    async fn rejects_header_folding_obs_fold() {
        let raw = b"GET / HTTP/1.1\r\nHost: 127.0.0.1:7879\r\nX-Foo: bar\r\n folded\r\n\r\n";
        let err = parse_raw(raw).await.unwrap_err();
        assert!(matches!(err, ParseError::Http { status: 400, .. }));
    }

    #[tokio::test]
    async fn rejects_chunked_transfer_encoding() {
        let raw = b"POST /api/tokens HTTP/1.1\r\nHost: 127.0.0.1:7879\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let err = parse_raw(raw).await.unwrap_err();
        assert!(matches!(
            err,
            ParseError::Http {
                status: 411 | 501,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn rejects_crlf_and_control_chars_in_path() {
        let raw = b"GET /foo\x00bar HTTP/1.1\r\nHost: 127.0.0.1:7879\r\n\r\n";
        let err = parse_raw(raw).await.unwrap_err();
        assert!(matches!(err, ParseError::Http { status: 400, .. }));

        let raw_space = b"GET /foo bar HTTP/1.1\r\nHost: 127.0.0.1:7879\r\n\r\n";
        let err_space = parse_raw(raw_space).await.unwrap_err();
        assert!(matches!(err_space, ParseError::Http { status: 400, .. }));
    }

    #[tokio::test]
    async fn enforces_header_and_body_size_limits() {
        let big_hdr = "X-Big: ".to_string() + &"a".repeat(MAX_HEADER_BYTES + 64);
        let raw_hdr = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:7879\r\n{big_hdr}\r\n\r\n");
        let err_hdr = parse_raw(raw_hdr.as_bytes()).await.unwrap_err();
        assert!(matches!(err_hdr, ParseError::Http { status: 431, .. }));

        let raw_body = format!(
            "POST /api/login HTTP/1.1\r\nHost: 127.0.0.1:7879\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let err_body = parse_raw(raw_body.as_bytes()).await.unwrap_err();
        assert!(matches!(err_body, ParseError::Http { status: 413, .. }));
    }

    #[tokio::test]
    async fn rejects_conflicting_content_lengths() {
        let raw = b"POST /api/login HTTP/1.1\r\nHost: 127.0.0.1:7879\r\nContent-Length: 5\r\nContent-Length: 10\r\n\r\nhello";
        let err = parse_raw(raw).await.unwrap_err();
        assert!(matches!(err, ParseError::Http { status: 400, .. }));
    }

    #[test]
    fn formats_multiline_sse_events() {
        let formatted = format_sse_event(Some(42), Some("agent"), "line1\nline2\r\nline3");
        assert_eq!(
            formatted,
            "id: 42\nevent: agent\ndata: line1\ndata: line2\ndata: line3\n\n"
        );

        let no_event = format_sse_event(None, None, "hello");
        assert_eq!(no_event, "data: hello\n\n");
    }

    #[tokio::test]
    async fn response_writes_security_headers() {
        let mut buf = Vec::new();
        HttpResponse::text(200, "ok")
            .write_to(&mut buf)
            .await
            .expect("write response");
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(text.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(text.contains("Cache-Control: no-store\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("\r\n\r\nok"));
    }
}
