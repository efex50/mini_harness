//! R3: optional RDP through a local `guacd`. The server performs the Guacamole handshake so
//! credentials pass straight into `connect` and are never stored or logged.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::fleet::proto::TUNNEL_CHUNK_BYTES;
use crate::fleet::tunnels::{TunnelEvent, TunnelHandle};

pub const RDP_PORT: u16 = 3389;
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_INSTRUCTION_BUFFER: usize = 4 * 1024 * 1024;
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(5);

/// `guacd` must be local: its protocol is plaintext and carries the RDP password, and the
/// one-shot splice listener is only bound on loopback.
pub fn parse_guacd_addr(raw: &str) -> anyhow::Result<SocketAddr> {
    let addr: SocketAddr = raw
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid guacd address `{raw}` (expected 127.0.0.1:4822)"))?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        anyhow::bail!("guacd address `{raw}` must be a loopback IP with a port");
    }
    Ok(addr)
}

/// Encodes one instruction (`LEN.VALUE,...;`, lengths in characters).
pub fn encode_instruction<S: AsRef<str>>(elements: &[S]) -> String {
    let mut out = String::new();
    for (i, e) in elements.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let e = e.as_ref();
        out.push_str(&format!("{}.{e}", e.chars().count()));
    }
    out.push(';');
    out
}

/// Parses the instruction at the start of `buf`: `Ok(None)` if incomplete.
pub fn parse_instruction(buf: &[u8]) -> Result<Option<(Vec<String>, usize)>, &'static str> {
    let mut pos = 0;
    let mut elements = Vec::new();
    loop {
        let mut len = 0usize;
        let digits_from = pos;
        loop {
            match buf.get(pos) {
                None => return Ok(None),
                Some(b'.') if pos > digits_from => break,
                Some(c @ b'0'..=b'9') if len <= MAX_INSTRUCTION_BUFFER => {
                    len = len * 10 + usize::from(c - b'0');
                    pos += 1;
                }
                Some(_) => return Err("malformed instruction length"),
            }
        }
        pos += 1;
        let start = pos;
        for _ in 0..len {
            let Some(&lead) = buf.get(pos) else {
                return Ok(None);
            };
            pos += match lead {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Err("invalid UTF-8"),
            };
        }
        let Some(&separator) = buf.get(pos) else {
            return Ok(None);
        };
        let value = std::str::from_utf8(&buf[start..pos]).map_err(|_| "invalid UTF-8")?;
        elements.push(value.to_string());
        pos += 1;
        match separator {
            b',' => {}
            b';' => return Ok(Some((elements, pos))),
            _ => return Err("malformed instruction separator"),
        }
    }
}

/// First WebSocket message from the browser. Deliberately not `Debug` or `Serialize`.
#[derive(Deserialize)]
pub struct RdpConnect {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    domain: String,
    #[serde(default = "default_width")]
    width: u32,
    #[serde(default = "default_height")]
    height: u32,
    #[serde(default)]
    security: String,
    #[serde(default)]
    ignore_cert: bool,
}

fn default_width() -> u32 {
    1280
}

fn default_height() -> u32 {
    720
}

impl RdpConnect {
    fn arg(&self, name: &str, splice_port: u16) -> String {
        match name {
            "hostname" => Ipv4Addr::LOCALHOST.to_string(),
            "port" => splice_port.to_string(),
            "username" => self.username.clone(),
            "password" => self.password.clone(),
            "domain" => self.domain.clone(),
            "width" => self.width.to_string(),
            "height" => self.height.to_string(),
            "dpi" => "96".to_string(),
            "security" if self.security.is_empty() => "any".to_string(),
            "security" => self.security.clone(),
            "ignore-cert" if self.ignore_cert => "true".to_string(),
            v if v.starts_with("VERSION_") => v.to_string(),
            _ => String::new(),
        }
    }
}

/// Accepts exactly one connection from `allowed`, then closes the listener.
pub async fn accept_one_from(
    listener: TcpListener,
    allowed: IpAddr,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    tokio::time::timeout(timeout, async {
        loop {
            let (stream, peer) = listener.accept().await?;
            if peer.ip() == allowed {
                return Ok(stream);
            }
        }
    })
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

/// Splices a TCP stream and a tunnel with flow control.
pub async fn splice_tunnel(mut tunnel: TunnelHandle, stream: TcpStream) -> String {
    let (mut read, mut write) = stream.into_split();
    let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
    loop {
        let room = tunnel.allowance().min(buf.len());
        tokio::select! {
            n = read.read(&mut buf[..room]), if room > 0 => match n {
                Ok(0) | Err(_) => return "guacd closed the connection".to_string(),
                Ok(n) => {
                    tunnel.send(&buf[..n]);
                }
            },
            event = tunnel.events.recv() => match event {
                Some(TunnelEvent::Data(data)) => {
                    if write.write_all(&data).await.is_err() {
                        return "guacd closed the connection".to_string();
                    }
                    tunnel.credit(data.len() as u64);
                }
                Some(TunnelEvent::Credit(_)) => {}
                Some(TunnelEvent::Closed(reason)) => return reason,
                None => return "tunnel closed".to_string(),
            },
        }
    }
}

async fn read_instruction<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Vec<String>, String> {
    loop {
        if let Some((elements, used)) = parse_instruction(buf)? {
            buf.drain(..used);
            return Ok(elements);
        }
        let mut chunk = [0u8; 8192];
        let n = tokio::time::timeout(STEP_TIMEOUT, reader.read(&mut chunk))
            .await
            .map_err(|_| "guacd timed out".to_string())?
            .map_err(|_| "guacd read failed".to_string())?;
        if n == 0 || buf.len() + n > MAX_INSTRUCTION_BUFFER {
            return Err("guacd closed the handshake".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn guac_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    guacd: &mut S,
    buf: &mut Vec<u8>,
    connect: RdpConnect,
    splice_port: u16,
) -> Result<(), String> {
    let write_err = |_| "guacd write failed".to_string();
    guacd
        .write_all(encode_instruction(&["select", "rdp"]).as_bytes())
        .await
        .map_err(write_err)?;
    let args = read_instruction(guacd, buf).await?;
    if args.first().map(String::as_str) != Some("args") {
        return Err("guacd did not offer RDP arguments".to_string());
    }
    let (width, height) = (connect.width.to_string(), connect.height.to_string());
    let mut out = encode_instruction(&["size", &width, &height, "96"]);
    out.push_str(&encode_instruction(&["audio"]));
    out.push_str(&encode_instruction(&["video"]));
    out.push_str(&encode_instruction(&["image", "image/png", "image/jpeg"]));
    let mut values = vec!["connect".to_string()];
    values.extend(args[1..].iter().map(|name| connect.arg(name, splice_port)));
    out.push_str(&encode_instruction(&values));
    drop(connect);
    guacd.write_all(out.as_bytes()).await.map_err(write_err)?;
    let ready = read_instruction(guacd, buf).await?;
    if ready.first().map(String::as_str) != Some("ready") {
        return Err("guacd refused the connection".to_string());
    }
    Ok(())
}

async fn relay_guac<S, G>(
    ws: &mut WebSocketStream<S>,
    guacd: &mut G,
    mut buf: Vec<u8>,
    still_valid: &impl Fn() -> bool,
) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
    G: AsyncRead + AsyncWrite + Unpin,
{
    let (mut read, mut write) = tokio::io::split(guacd);
    let mut chunk = vec![0u8; 16 * 1024];
    let mut tick = tokio::time::interval(REVALIDATE_INTERVAL);
    loop {
        // Forward only whole instructions in each text frame.
        let mut complete = 0;
        loop {
            match parse_instruction(&buf[complete..]) {
                Ok(Some((_, used))) => complete += used,
                Ok(None) => break,
                Err(err) => return err.to_string(),
            }
        }
        if complete > 0 {
            let rest = buf.split_off(complete);
            let Ok(text) = String::from_utf8(std::mem::replace(&mut buf, rest)) else {
                return "invalid UTF-8 from guacd".to_string();
            };
            if ws.send(Message::Text(text.into())).await.is_err() {
                return "viewer disconnected".to_string();
            }
        }
        tokio::select! {
            n = read.read(&mut chunk) => match n {
                Ok(0) | Err(_) => return "guacd closed the session".to_string(),
                Ok(n) if buf.len() + n <= MAX_INSTRUCTION_BUFFER => {
                    buf.extend_from_slice(&chunk[..n]);
                }
                Ok(_) => return "guacd instruction too large".to_string(),
            },
            message = ws.next() => match message {
                // Tunnel-internal instructions (empty opcode, e.g. ping) are echoed, not forwarded.
                Some(Ok(Message::Text(text))) if text.starts_with("0.,") => {
                    if ws.send(Message::Text(text)).await.is_err() {
                        return "viewer disconnected".to_string();
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if write.write_all(text.as_bytes()).await.is_err() {
                        return "guacd closed the session".to_string();
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                _ => return "viewer disconnected".to_string(),
            },
            _ = tick.tick() => {
                if !still_valid() {
                    return "credential revoked".to_string();
                }
            }
        }
    }
}

/// Runs one RDP session over `ws`. Returns why it ended.
pub async fn run_rdp_session<S>(
    ws: &mut WebSocketStream<S>,
    tunnel: TunnelHandle,
    guacd_addr: SocketAddr,
    still_valid: impl Fn() -> bool,
) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let first = tokio::time::timeout(STEP_TIMEOUT, ws.next()).await;
    let connect: Option<RdpConnect> = match first {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(&text).ok(),
        _ => None,
    };
    // The parse error is not echoed: it could quote the password.
    let Some(connect) = connect else {
        return "expected an RDP connect message".to_string();
    };
    if !still_valid() {
        return "credential revoked".to_string();
    }
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
        Ok(l) => l,
        Err(err) => return format!("splice listener failed: {err}"),
    };
    let Ok(splice_port) = listener.local_addr().map(|a| a.port()) else {
        return "splice listener failed".to_string();
    };
    let tunnel_id = tunnel.id.clone();
    let splice = async {
        match accept_one_from(listener, guacd_addr.ip(), ACCEPT_TIMEOUT).await {
            Ok(stream) => splice_tunnel(tunnel, stream).await,
            Err(err) => format!("guacd never connected: {err}"),
        }
    };
    let session = async {
        let mut guacd =
            match tokio::time::timeout(STEP_TIMEOUT, TcpStream::connect(guacd_addr)).await {
                Ok(Ok(s)) => s,
                _ => return format!("cannot reach guacd at {guacd_addr}"),
            };
        let mut buf = Vec::new();
        if let Err(err) = guac_handshake(&mut guacd, &mut buf, connect, splice_port).await {
            return err;
        }
        // What guacamole-common-js expects first: the tunnel's own id.
        let hello = encode_instruction(&["", &tunnel_id]);
        if ws.send(Message::Text(hello.into())).await.is_err() {
            return "viewer disconnected".to_string();
        }
        relay_guac(ws, &mut guacd, buf, &still_valid).await
    };
    tokio::pin!(splice, session);
    tokio::select! {
        reason = &mut session => reason,
        reason = &mut splice => {
            // Let guacd's final error instruction reach the viewer.
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut session).await;
            reason
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guacd_addr_must_be_loopback() {
        assert!(parse_guacd_addr("127.0.0.1:4822").is_ok());
        assert!(parse_guacd_addr("[::1]:4822").is_ok());
        for bad in [
            "10.0.0.5:4822",
            "0.0.0.0:4822",
            "localhost:4822",
            "127.0.0.1:0",
            "x",
        ] {
            assert!(parse_guacd_addr(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn instruction_framing_counts_characters() {
        let encoded = encode_instruction(&["name", "ğü€", ""]);
        assert_eq!(encoded, "4.name,3.ğü€,0.;");
        let bytes = encoded.as_bytes();
        for cut in 0..bytes.len() {
            assert_eq!(parse_instruction(&bytes[..cut]), Ok(None), "{cut}");
        }
        let (elements, used) = parse_instruction(bytes).unwrap().unwrap();
        assert_eq!(elements, ["name", "ğü€", ""]);
        assert_eq!(used, bytes.len());
        assert!(parse_instruction(b"x.abc;").is_err());
        assert!(parse_instruction(b"1.ab;").is_err());
    }

    #[tokio::test]
    async fn splice_listener_accepts_only_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(TcpStream::connect(addr));
        let allowed = IpAddr::from([127, 0, 0, 1]);
        accept_one_from(listener, allowed, Duration::from_secs(2))
            .await
            .unwrap();
        client.await.unwrap().unwrap();
        assert!(TcpStream::connect(addr).await.is_err(), "listener closed");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _wrong_peer = TcpStream::connect(addr).await.unwrap();
        let other = IpAddr::from([127, 0, 0, 2]);
        assert!(
            accept_one_from(listener, other, Duration::from_millis(100))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn handshake_sends_splice_target_and_credentials_only_in_connect() {
        let (mut ours, mut guacd) = tokio::io::duplex(16 * 1024);
        let fake = tokio::spawn(async move {
            let mut buf = Vec::new();
            let select = read_instruction(&mut guacd, &mut buf).await.unwrap();
            assert_eq!(select, ["select", "rdp"]);
            let args = ["args", "VERSION_1_5_0", "hostname", "port", "password", "x"];
            guacd
                .write_all(encode_instruction(&args).as_bytes())
                .await
                .unwrap();
            loop {
                let ins = read_instruction(&mut guacd, &mut buf).await.unwrap();
                if ins[0] == "connect" {
                    guacd.write_all(b"5.ready,2.id;").await.unwrap();
                    return ins;
                }
                assert!(!ins.iter().any(|e| e == "s3cret"));
            }
        });
        let connect: RdpConnect = serde_json::from_str(r#"{"password":"s3cret"}"#).unwrap();
        guac_handshake(&mut ours, &mut Vec::new(), connect, 4567)
            .await
            .unwrap();
        assert_eq!(
            fake.await.unwrap(),
            [
                "connect",
                "VERSION_1_5_0",
                "127.0.0.1",
                "4567",
                "s3cret",
                ""
            ]
        );
    }
}
