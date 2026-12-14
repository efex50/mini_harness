<!-- synced_at: 61aa028 -->

### tls

[Source](../../src/tls.rs)

`ServerStream` has a blanket implementation for types satisfying Tokio `AsyncRead + AsyncWrite + Unpin + Send`. PROXY policy is evaluated before TLS.

→ [crates/harness-core/API.md#tls](../../../harness-core/API.md#tls)

```rust
pub async fn accept_client( stream: TcpStream, peer: SocketAddr, proxy: &ProxyProtocolConfig, acceptor: Option<&TlsAcceptor>, ) -> anyhow::Result<(SocketAddr, Box<dyn ServerStream>)>;
pub fn generate_self_signed_cert( sans: &[String], cert_out: &Path, key_out: &Path, ) -> anyhow::Result<()>;
```

- `accept_client` — Consumes the PROXY header (if configured) *before* TLS, returning the effective client address together with the stream carrying the application protocol.

#### ServerStream

A server-side byte stream after PROXY header and TLS processing.

```rust
pub trait ServerStream: AsyncRead + AsyncWrite + Unpin + Send {

}
```

Workspace types → [crates/harness-core/API.md#ProxyProtocolConfig](../../../harness-core/API.md#proxyprotocolconfig).

