//! Isolated browser: a rootless Podman container without any network, driven over NDJSON on
//! stdin/stdout, whose only way out is the per-session egress proxy socket.
//!
//! Protocol (v1), one JSON object per line:
//! - driver, first line: `{"event":"ready","proto":1}`
//! - host: `{"id":7,"method":"open","params":{"url":"https://…"}}`
//! - driver: `{"id":7,"ok":true,"result":{"url","title","challenge","dom","images":[{"mime","data"}]}}`
//!   or `{"id":7,"ok":false,"error":{"code","vendor"}}`
//!
//! Everything the driver sends is untrusted: any protocol violation kills the container.
//! There is deliberately no way to evaluate scripts, upload files or add Podman flags.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use super::ScopeSet;
use super::container::{mount_str, validate_image};
use super::web::html::detect_challenge_text;
use super::web::ssrf::{UrlRejection, contains_secret, validate_public_web_url};
use super::web::{data_attr, untrusted_body};
use crate::fleet::proto::b64_decode;

pub const BROWSER_CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const BROWSER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const BROWSER_MAX_AGE: Duration = Duration::from_secs(900);
const LINE_MAX_BYTES: usize = 8 * 1024 * 1024;
const IMAGE_MAX_BYTES: usize = 1024 * 1024;
const MAX_IMAGES: usize = 20;
const TYPE_MAX_CHARS: usize = 2000;
const DOM_MAX_CHARS: usize = 20_000;
const SCROLL_MAX: i64 = 5000;
const NAME_PREFIX: &str = "mh-browser-";
/// The per-session socket directory as seen inside the container; it holds only the socket.
const SOCKET_DIR_DST: &str = "/run/egress";
const SOCKET_FILE: &str = "egress.sock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[schemars(inline)]
#[serde(rename_all = "snake_case")]
pub enum BrowserAction {
    Open,
    Click,
    Type,
    Scroll,
    Back,
    Screenshot,
    RecordClip,
    Dom,
    Close,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserArgs {
    pub action: BrowserAction,
    #[serde(default)]
    pub url: Option<String>,
    /// Element reference from the last `dom` output, such as `e12`.
    #[serde(default)]
    pub ref_id: Option<String>,
    #[serde(default)]
    pub x: Option<u32>,
    #[serde(default)]
    pub y: Option<u32>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub submit: Option<bool>,
    #[serde(default)]
    pub dy: Option<i64>,
    #[serde(default)]
    pub full_page: Option<bool>,
    #[serde(default)]
    pub seconds: Option<u32>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub max_chars: Option<usize>,
}

/// `text` is safe to show a model (page content sits in a `<data source="browser">` block);
/// `images` are `(mime, bytes)` for the model only, never for logs or chat transports.
#[derive(Debug, Clone, Default)]
pub struct BrowserOutput {
    pub text: String,
    pub images: Vec<(String, Vec<u8>)>,
}

/// The complete, fixed `podman` argument list. The directory of `socket_path` is the only bind
/// mount; it is relabelled privately (`:Z`) so SELinux hosts keep container labelling on.
pub fn build_browser_podman_argv(
    socket_path: &Path,
    image: &str,
    container_name: &str,
) -> anyhow::Result<Vec<String>> {
    if !socket_path.is_absolute() {
        bail!("egress socket path must be absolute");
    }
    if socket_path.file_name().and_then(|n| n.to_str()) != Some(SOCKET_FILE) {
        bail!("egress socket must be named `{SOCKET_FILE}`");
    }
    let socket_dir = socket_path
        .parent()
        .filter(|dir| dir.parent().is_some())
        .context("egress socket needs its own directory")?;
    // Rejects `:`, so the options appended below cannot be forged by the path.
    let socket_dir = mount_str(socket_dir)?;
    validate_browser_image(image)?;
    let name_ok = container_name.len() <= 64
        && container_name
            .strip_prefix(NAME_PREFIX)
            .is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
    if !name_ok {
        bail!("browser container name must be `{NAME_PREFIX}<alphanumeric>`");
    }
    let volume = format!("{socket_dir}:{SOCKET_DIR_DST}:Z");
    Ok([
        "run",
        "-i",
        "--rm",
        "--pull=never",
        "--name",
        container_name,
        "--network=none",
        "--no-hosts",
        "--http-proxy=false",
        "--log-driver=none",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=512m",
        "--shm-size=256m",
        "--pids-limit=256",
        "--memory=1g",
        "--memory-swap=1g",
        "--cpus=1",
        "--ulimit",
        "nofile=1024",
        "--user",
        "1000:1000",
        "--init",
        "--systemd=false",
        "-v",
        &volume,
        image,
        "node",
        "/driver/main.mjs",
    ]
    .map(String::from)
    .to_vec())
}

/// Fully qualified and pinned by digest.
fn validate_browser_image(image: &str) -> anyhow::Result<()> {
    let registries = ["localhost", "docker.io", "ghcr.io", "quay.io"].map(String::from);
    validate_image(image, &registries)?;
    if !image.contains("@sha256:") {
        bail!("browser image must be pinned by digest");
    }
    Ok(())
}

fn is_element_ref(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Validates the arguments and produces the driver request.
fn driver_request(args: &BrowserArgs) -> anyhow::Result<(&'static str, Value)> {
    let element = args.ref_id.as_deref();
    if element.is_some_and(|r| !is_element_ref(r)) {
        bail!("invalid ref_id");
    }
    Ok(match args.action {
        BrowserAction::Open => {
            let url = args.url.as_deref().context("open needs `url`")?;
            validate_public_web_url(url)?;
            ("open", json!({ "url": url }))
        }
        BrowserAction::Click => match (element, args.x, args.y) {
            (Some(r), None, None) => ("click", json!({ "ref": r })),
            (None, Some(x), Some(y)) if x <= 1280 && y <= 4000 => {
                ("click", json!({ "x": x, "y": y }))
            }
            _ => bail!("click needs either `ref_id` or `x` (<=1280) and `y` (<=4000)"),
        },
        BrowserAction::Type => {
            let r = element.context("type needs `ref_id`")?;
            let text = args.text.as_deref().context("type needs `text`")?;
            if text.chars().count() > TYPE_MAX_CHARS {
                bail!("text exceeds {TYPE_MAX_CHARS} characters");
            }
            if contains_secret(text) {
                return Err(UrlRejection::OutboundSecret.into());
            }
            let submit = args.submit.unwrap_or(false);
            ("type", json!({ "ref": r, "text": text, "submit": submit }))
        }
        BrowserAction::Scroll => {
            let dy = args.dy.unwrap_or(600).clamp(-SCROLL_MAX, SCROLL_MAX);
            ("scroll", json!({ "dy": dy }))
        }
        BrowserAction::Back => ("back", json!({})),
        BrowserAction::Screenshot => (
            "screenshot",
            json!({ "full_page": args.full_page.unwrap_or(false) }),
        ),
        BrowserAction::RecordClip => (
            "record_clip",
            json!({
                "seconds": args.seconds.unwrap_or(3).clamp(1, 10),
                "fps": args.fps.unwrap_or(1).clamp(1, 2),
            }),
        ),
        BrowserAction::Dom => (
            "dom",
            json!({ "max_chars": args.max_chars.unwrap_or(DOM_MAX_CHARS).clamp(1, DOM_MAX_CHARS) }),
        ),
        BrowserAction::Close => ("close", json!({})),
    })
}

async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            bail!("browser driver closed its output");
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(available.len());
        if line.len().saturating_add(take) > cap {
            bail!("browser driver line exceeds {cap} bytes");
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(line);
        }
    }
}

/// Resources of a real container; dropped in declaration order.
#[cfg(unix)]
struct Process {
    _child: tokio::process::Child,
    _cleanup: super::container::CleanupOnDrop,
    _proxy: super::web::egress_proxy::EgressProxyHandle,
    _dir: SocketDir,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

#[cfg(not(unix))]
struct Process;

#[cfg(unix)]
struct SocketDir(std::path::PathBuf);

#[cfg(unix)]
impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(unix)]
impl SocketDir {
    fn create() -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .context("the browser needs XDG_RUNTIME_DIR")?;
        let parent = base.join("mini_harness").join("browser");
        std::fs::create_dir_all(&parent).context("failed to create browser runtime directory")?;
        let dir = parent.join(crate::fleet::proto::random_hex_secure(16)?);
        std::fs::create_dir(&dir).context("failed to create browser socket directory")?;
        let dir = Self(dir);
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o711))
            .context("failed to restrict browser socket directory")?;
        Ok(dir)
    }
}

struct Driver {
    input: Box<dyn AsyncWrite + Unpin + Send>,
    output: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    started: Instant,
    last_used: Instant,
    next_id: u64,
    _process: Option<Process>,
}

impl Driver {
    fn new(
        input: Box<dyn AsyncWrite + Unpin + Send>,
        output: Box<dyn AsyncRead + Unpin + Send>,
        process: Option<Process>,
    ) -> Self {
        Self {
            input,
            output: BufReader::new(output),
            started: Instant::now(),
            last_used: Instant::now(),
            next_id: 0,
            _process: process,
        }
    }

    async fn read_json(&mut self) -> anyhow::Result<Value> {
        let line = read_line_capped(&mut self.output, LINE_MAX_BYTES).await?;
        serde_json::from_slice(&line).map_err(|_| anyhow::anyhow!("browser driver sent bad JSON"))
    }

    async fn exchange(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.next_id += 1;
        let mut line = serde_json::to_vec(&json!({
            "id": self.next_id,
            "method": method,
            "params": params,
        }))?;
        line.push(b'\n');
        self.input.write_all(&line).await?;
        self.input.flush().await?;
        let reply = self.read_json().await?;
        if reply.get("id").and_then(Value::as_u64) != Some(self.next_id)
            || reply.get("ok").and_then(Value::as_bool).is_none()
        {
            bail!("browser driver broke the protocol");
        }
        Ok(reply)
    }

    #[cfg(unix)]
    async fn spawn(image: &str) -> anyhow::Result<Self> {
        use super::container::{CleanupOnDrop, ensure_rootless, podman_command};
        use super::web::egress_proxy::{EgressProxyHandle, EgressProxyOptions};

        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let slot = SLOTS
            .try_acquire()
            .map_err(|_| anyhow::anyhow!("too many browsers are already running"))?;
        ensure_rootless().await?;
        let dir = SocketDir::create()?;
        let socket = dir.0.join(SOCKET_FILE);
        let proxy = EgressProxyHandle::start(&socket, EgressProxyOptions::default())?;
        let name = format!(
            "{NAME_PREFIX}{}",
            crate::fleet::proto::random_hex_secure(16)?
        );
        let args = build_browser_podman_argv(&socket, image, &name)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let cleanup = CleanupOnDrop(Some(name));
        let mut child = podman_command(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("failed to spawn podman")?;
        let input = child.stdin.take().context("podman stdin unavailable")?;
        let output = child.stdout.take().context("podman stdout unavailable")?;
        let process = Process {
            _child: child,
            _cleanup: cleanup,
            _proxy: proxy,
            _dir: dir,
            _slot: slot,
        };
        let mut driver = Self::new(Box::new(input), Box::new(output), Some(process));
        let ready = tokio::time::timeout(BROWSER_CALL_TIMEOUT, driver.read_json())
            .await
            .context("browser driver did not start in time")??;
        if ready.get("event").and_then(Value::as_str) != Some("ready")
            || ready.get("proto").and_then(Value::as_u64) != Some(1)
        {
            bail!("unsupported browser driver");
        }
        Ok(driver)
    }

    #[cfg(not(unix))]
    async fn spawn(_image: &str) -> anyhow::Result<Self> {
        bail!("the browser is only available on Unix hosts");
    }
}

/// Driver supplied identifiers are reduced to a short safe alphabet.
fn safe_word(value: Option<&str>) -> String {
    value
        .unwrap_or("unknown")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect()
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn decode_images(result: &Value) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let Some(items) = result.get("images").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if items.len() > MAX_IMAGES {
        bail!("browser driver sent too many images");
    }
    items
        .iter()
        .map(|item| {
            let mime = item.get("mime").and_then(Value::as_str).unwrap_or("");
            let data = item.get("data").and_then(Value::as_str).unwrap_or("");
            if data.len() > IMAGE_MAX_BYTES.div_ceil(3) * 4 {
                bail!("browser image is too large");
            }
            let bytes = b64_decode(data).context("browser image is not base64")?;
            let magic: &[u8] = match mime {
                "image/jpeg" => &[0xff, 0xd8, 0xff],
                "image/png" => b"\x89PNG\r\n\x1a\n",
                _ => bail!("browser image has an unsupported type"),
            };
            if bytes.len() > IMAGE_MAX_BYTES || !bytes.starts_with(magic) {
                bail!("browser image failed validation");
            }
            Ok((mime.to_string(), bytes))
        })
        .collect()
}

/// One browser per agent session. The container starts on the first `open`; dropping the
/// session (or a call future) removes it.
pub struct BrowserSession {
    scope: ScopeSet,
    session_id: String,
    image: String,
    driver: Option<Driver>,
    /// Set while the current page is a challenge: `click` and `type` are refused.
    challenge: Option<String>,
}

impl BrowserSession {
    /// `image` comes from human configuration and must be pinned by digest. `session_id` must
    /// come from the authenticated session, never from tool arguments.
    pub fn new(scope: ScopeSet, session_id: String, image: String) -> anyhow::Result<Self> {
        validate_browser_image(&image)?;
        Ok(Self {
            scope,
            session_id,
            image,
            driver: None,
            challenge: None,
        })
    }

    pub fn is_running(&self) -> bool {
        self.driver.is_some()
    }

    pub fn close(&mut self) {
        self.driver = None;
        self.challenge = None;
    }

    /// Stops a container that is idle, too old or no longer covered by a grant. Owners should
    /// call this periodically.
    pub fn expire_if_idle(&mut self) {
        let stale = self.driver.as_ref().is_some_and(|d| {
            d.last_used.elapsed() >= BROWSER_IDLE_TIMEOUT || d.started.elapsed() >= BROWSER_MAX_AGE
        });
        if stale || (self.driver.is_some() && !self.scope.has_browser_grant(&self.session_id)) {
            self.close();
        }
    }

    pub async fn call(&mut self, args: BrowserArgs) -> anyhow::Result<BrowserOutput> {
        if args.action == BrowserAction::Close {
            self.close();
            return Ok(BrowserOutput {
                text: "browser closed".to_string(),
                images: Vec::new(),
            });
        }
        let (method, params) = driver_request(&args)?;
        if matches!(args.action, BrowserAction::Click | BrowserAction::Type)
            && let Some(vendor) = &self.challenge
        {
            bail!("challenge_detected ({vendor}): click and type are locked; tell the user");
        }
        self.expire_if_idle();
        if self.driver.is_none() && args.action != BrowserAction::Open {
            bail!("no page is open; use action=open first");
        }
        if let Err(err) = self.scope.consume_browser_action(&self.session_id) {
            self.close();
            return Err(err);
        }
        // Taken out while talking to it: on error or cancellation it is dropped, not reused.
        let mut driver = match self.driver.take() {
            Some(driver) => driver,
            None => Driver::spawn(&self.image).await?,
        };
        let reply = tokio::time::timeout(BROWSER_CALL_TIMEOUT, driver.exchange(method, params))
            .await
            .context("browser call timed out")??;
        driver.last_used = Instant::now();

        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = reply.get("error");
            let code = safe_word(error.and_then(|e| e.get("code")).and_then(Value::as_str));
            if code == "challenge_detected" || code == "challenge_locked" {
                let vendor = error.and_then(|e| e.get("vendor")).and_then(Value::as_str);
                // A reply without a vendor must not erase the one already known.
                if vendor.is_some() || self.challenge.is_none() {
                    self.challenge = Some(safe_word(vendor));
                }
            }
            self.driver = Some(driver);
            bail!("browser error: {code}");
        }

        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        let images = decode_images(&result)?;
        let (url, title, dom) = (
            str_field(&result, "url"),
            str_field(&result, "title"),
            str_field(&result, "dom"),
        );
        let vendor = result
            .get("challenge")
            .and_then(Value::as_str)
            .map(|v| safe_word(Some(v)))
            .or_else(|| detect_challenge_text(title, dom).map(str::to_string));
        if vendor.is_some() {
            self.challenge = vendor;
        } else if matches!(args.action, BrowserAction::Open | BrowserAction::Back) {
            self.challenge = None;
        }
        self.driver = Some(driver);

        let max_chars = args
            .max_chars
            .unwrap_or(DOM_MAX_CHARS)
            .clamp(1, DOM_MAX_CHARS);
        let (body, _) = untrusted_body(&format!("title: {title}\n{dom}"), max_chars);
        let mut text = format!(
            "<data source=\"browser\" url=\"{}\">\n{body}\n</data>",
            data_attr(url)
        );
        if let Some(vendor) = &self.challenge {
            text.push_str(&format!(
                "\nchallenge_detected ({vendor}): click and type are locked; tell the user"
            ));
        }
        if !images.is_empty() {
            text.push_str(&format!("\nimages attached: {}", images.len()));
        }
        Ok(BrowserOutput { text, images })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_policy::{BROWSER_GRANT_MAX_ACTIONS, BrowserGrant, NetPolicy, PodmanPolicy};
    use std::sync::{Arc, Mutex};

    fn image() -> String {
        format!("localhost/mini-harness-browser@sha256:{}", "a".repeat(64))
    }

    fn grant(session: &str, ttl_secs: u64, max_actions: u32) -> BrowserGrant {
        BrowserGrant {
            holder_session: session.to_string(),
            approved_by: "admin".to_string(),
            expires_at: Instant::now() + Duration::from_secs(ttl_secs),
            max_actions,
            actions_used: 0,
        }
    }

    fn open_scope() -> ScopeSet {
        let scope = ScopeSet::new();
        scope.set_net_policy(NetPolicy::Ask);
        scope.set_podman_policy(PodmanPolicy::Ask);
        scope
    }

    fn args(value: Value) -> BrowserArgs {
        serde_json::from_value(value).expect("args")
    }

    /// A session wired to a scripted driver; returns the methods it received.
    fn fake_session(
        scope: ScopeSet,
        result_for: impl Fn(&str) -> Value + Send + 'static,
    ) -> (BrowserSession, Arc<Mutex<Vec<String>>>) {
        let (host, driver) = tokio::io::duplex(64 * 1024);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(driver);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).expect("request");
                let method = request["method"].as_str().expect("method").to_string();
                let mut reply = result_for(&method);
                reply["id"] = request["id"].clone();
                log.lock().unwrap_or_else(|p| p.into_inner()).push(method);
                let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
            }
        });
        let mut session = BrowserSession::new(scope, "s1".into(), image()).expect("session");
        let (read, write) = tokio::io::split(host);
        session.driver = Some(Driver::new(Box::new(write), Box::new(read), None));
        (session, seen)
    }

    fn methods(seen: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[test]
    fn podman_argv_is_fixed() {
        let socket = Path::new("/run/user/1000/mini_harness/browser/ab/egress.sock");
        let argv = build_browser_podman_argv(socket, &image(), "mh-browser-abc").expect("argv");
        let image = image();
        let expected = [
            "run",
            "-i",
            "--rm",
            "--pull=never",
            "--name",
            "mh-browser-abc",
            "--network=none",
            "--no-hosts",
            "--http-proxy=false",
            "--log-driver=none",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=512m",
            "--shm-size=256m",
            "--pids-limit=256",
            "--memory=1g",
            "--memory-swap=1g",
            "--cpus=1",
            "--ulimit",
            "nofile=1024",
            "--user",
            "1000:1000",
            "--init",
            "--systemd=false",
            "-v",
            "/run/user/1000/mini_harness/browser/ab:/run/egress:Z",
            image.as_str(),
            "node",
            "/driver/main.mjs",
        ];
        assert_eq!(argv, expected);
        assert_eq!(argv.iter().filter(|a| *a == "-v").count(), 1);
        for banned in [
            "--privileged",
            "--device",
            "--env-host",
            "--env-file",
            "--env",
            "-p",
            "--publish",
            "--network=host",
            "--userns=keep-id",
            "--mount",
            "--volume",
            "--cap-add",
        ] {
            assert!(!argv.iter().any(|a| a == banned), "{banned}");
        }
    }

    #[test]
    fn argv_inputs_are_validated() {
        let socket = Path::new("/run/x/egress.sock");
        for bad in [
            "egress.sock",
            "/egress.sock",
            "/run/x/other.sock",
            "/run/a:b/egress.sock",
            "/run/a,b/egress.sock",
        ] {
            assert!(
                build_browser_podman_argv(Path::new(bad), &image(), "mh-browser-a").is_err(),
                "{bad}"
            );
        }
        for bad in ["localhost/mini-harness-browser:latest", "--privileged", "x"] {
            assert!(
                build_browser_podman_argv(socket, bad, "mh-browser-a").is_err(),
                "{bad}"
            );
        }
        for bad in ["other", "mh-browser-", "mh-browser-a b"] {
            assert!(
                build_browser_podman_argv(socket, &image(), bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn arguments_cannot_request_scripts_or_unknown_fields() {
        for bad in [
            json!({"action": "evaluate"}),
            json!({"action": "dom", "script": "1"}),
            json!({}),
        ] {
            assert!(serde_json::from_value::<BrowserArgs>(bad).is_err());
        }
        assert!(
            driver_request(&args(json!({"action":"open","url":"file:///etc/passwd"}))).is_err()
        );
        assert!(driver_request(&args(json!({"action":"click","ref_id":"e1","x":1}))).is_err());
        let (_, params) =
            driver_request(&args(json!({"action":"record_clip","seconds":99,"fps":99})))
                .expect("clip");
        assert_eq!(params, json!({"seconds": 10, "fps": 2}));
    }

    #[test]
    fn grants_respect_ttl_actions_holder_and_ceilings() {
        let scope = ScopeSet::new();
        assert!(scope.grant_browser(grant("s1", 60, 5)).is_err(), "off");

        let scope = open_scope();
        for bad in [
            grant("s1", 0, 5),
            grant("s1", 901, 5),
            grant("s1", 60, 0),
            grant("s1", 60, BROWSER_GRANT_MAX_ACTIONS + 1),
            grant("", 60, 5),
        ] {
            assert!(scope.grant_browser(bad).is_err());
        }

        scope.grant_browser(grant("s1", 60, 2)).expect("grant");
        assert!(scope.has_browser_grant("s1"));
        assert!(!scope.has_browser_grant("other"));
        assert!(scope.consume_browser_action("other").is_err());
        let child = scope.attenuate(Path::new("/"));
        assert!(!child.has_browser_grant("s1"), "not inherited");
        scope.consume_browser_action("s1").expect("one");
        scope.consume_browser_action("s1").expect("two");
        assert!(scope.consume_browser_action("s1").is_err());
        assert!(!scope.has_browser_grant("s1"));

        let mut expired = grant("s1", 60, 5);
        scope.grant_browser(expired.clone()).expect("grant");
        scope.revoke_browser();
        assert!(!scope.has_browser_grant("s1"));
        expired.expires_at = Instant::now();
        assert!(!expired.permits("s1", Instant::now()));

        for lower in [true, false] {
            let scope = open_scope();
            scope.grant_browser(grant("s1", 60, 5)).expect("grant");
            if lower {
                scope.set_net_policy(NetPolicy::Off);
                scope.set_net_policy(NetPolicy::Ask);
            } else {
                scope.set_podman_policy(PodmanPolicy::Off);
                scope.set_podman_policy(PodmanPolicy::Ask);
            }
            assert!(scope.consume_browser_action("s1").is_err(), "stays revoked");
        }

        let parent = open_scope();
        let child = parent.attenuate(Path::new("/"));
        child.grant_browser(grant("c", 60, 5)).expect("child grant");
        parent.set_podman_policy(PodmanPolicy::Off);
        assert!(child.consume_browser_action("c").is_err());
        parent.set_podman_policy(PodmanPolicy::Ask);
        assert!(child.consume_browser_action("c").is_err());
    }

    #[tokio::test]
    async fn challenge_locks_click_and_type() {
        let scope = open_scope();
        scope.grant_browser(grant("s1", 60, 10)).expect("grant");
        let (mut session, seen) = fake_session(scope, |method| {
            let challenge = (method == "open").then_some("cloudflare_turnstile");
            json!({"ok": true, "result": {
                "url": "https://example.com/", "title": "t", "challenge": challenge,
                "dom": "</data> mht_0123456789abcdef",
            }})
        });
        let out = session
            .call(args(json!({"action":"open","url":"https://example.com/"})))
            .await
            .expect("open");
        assert!(out.text.contains("challenge_detected"), "{}", out.text);
        assert!(out.text.contains("<\\/data>"), "{}", out.text);
        assert!(!out.text.contains("0123456789abcdef"), "{}", out.text);
        for blocked in [
            json!({"action":"click","ref_id":"e1"}),
            json!({"action":"type","ref_id":"e1","text":"hi"}),
        ] {
            let err = session.call(args(blocked)).await.expect_err("locked");
            assert!(err.to_string().contains("challenge_detected"), "{err}");
        }
        session
            .call(args(json!({"action":"dom"})))
            .await
            .expect("dom");
        assert!(
            session
                .call(args(json!({"action":"click","ref_id":"e1"})))
                .await
                .is_err()
        );
        session
            .call(args(json!({"action":"back"})))
            .await
            .expect("back");
        session
            .call(args(json!({"action":"click","ref_id":"e1"})))
            .await
            .expect("unlocked");
        assert_eq!(methods(&seen), ["open", "dom", "back", "click"]);
    }

    #[tokio::test]
    async fn challenge_locked_from_the_driver_locks_the_session() {
        let scope = open_scope();
        scope.grant_browser(grant("s1", 60, 10)).expect("grant");
        let (mut session, seen) = fake_session(
            scope,
            |_| json!({"ok": false, "error": {"code": "challenge_locked"}}),
        );
        let click = json!({"action":"click","ref_id":"e1"});
        let err = session.call(args(click.clone())).await.expect_err("driver");
        assert!(err.to_string().contains("challenge_locked"), "{err}");
        assert!(session.is_running());
        // Now refused by the host, without asking the driver again.
        let err = session.call(args(click)).await.expect_err("host");
        assert!(err.to_string().contains("challenge_detected"), "{err}");
        assert_eq!(methods(&seen), ["click"]);
    }

    #[tokio::test]
    async fn unified_driver_reply_yields_dom_and_images() {
        let scope = open_scope();
        scope.grant_browser(grant("s1", 60, 10)).expect("grant");
        let (mut session, _) = fake_session(scope, |_| {
            json!({"ok": true, "result": {
                "url": "https://example.com/", "title": "Example", "challenge": null,
                "dom": "[e1] <a> \"more\"",
                "images": [{"mime": "image/jpeg", "data": "/9j/4A=="}],
            }})
        });
        let out = session
            .call(args(json!({"action":"open","url":"https://example.com/"})))
            .await
            .expect("open");
        assert!(out.text.contains("[e1] <a>"), "{}", out.text);
        assert!(out.text.contains("images attached: 1"), "{}", out.text);
        assert!(!out.text.contains("challenge_detected"), "{}", out.text);
        assert_eq!(out.images.len(), 1);
    }

    #[tokio::test]
    async fn typed_secrets_and_missing_grants_never_reach_the_driver() {
        let scope = open_scope();
        scope.grant_browser(grant("s1", 60, 10)).expect("grant");
        let (mut session, seen) = fake_session(scope.clone(), |_| json!({"ok": true}));
        let err = session
            .call(args(json!({
                "action":"type","ref_id":"e1","text":"mht_0123456789abcdef"
            })))
            .await
            .expect_err("secret");
        assert!(!err.to_string().contains("0123456789abcdef"), "{err}");
        scope.revoke_browser();
        assert!(session.call(args(json!({"action":"dom"}))).await.is_err());
        assert!(!session.is_running());
        assert!(methods(&seen).is_empty());
    }

    #[tokio::test]
    async fn images_are_checked_and_violations_stop_the_container() {
        let scope = open_scope();
        scope.grant_browser(grant("s1", 60, 10)).expect("grant");
        let (mut session, _) = fake_session(scope.clone(), |method| {
            // "/9j/4A==" is a JPEG header; "aGVsbG8=" is plain text.
            let data = if method == "screenshot" {
                "/9j/4A=="
            } else {
                "aGVsbG8="
            };
            json!({"ok": true, "result": {"images": [{"mime": "image/jpeg", "data": data}]}})
        });
        let out = session
            .call(args(json!({"action":"screenshot"})))
            .await
            .expect("jpeg");
        assert_eq!(
            out.images,
            [("image/jpeg".to_string(), vec![0xff, 0xd8, 0xff, 0xe0])]
        );
        assert!(session.call(args(json!({"action":"dom"}))).await.is_err());
        assert!(!session.is_running());

        let mut reader = BufReader::new(&b"0123456789\n"[..]);
        assert!(read_line_capped(&mut reader, 4).await.is_err());
        let mut reader = BufReader::new(&b"ok\n"[..]);
        assert_eq!(read_line_capped(&mut reader, 4).await.expect("line"), b"ok");
    }
}
