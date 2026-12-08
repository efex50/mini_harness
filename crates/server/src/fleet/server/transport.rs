use super::*;

pub(super) struct AbortHandle {
    aborted: AtomicBool,
    read_waker: AtomicWaker,
    write_waker: AtomicWaker,
}

impl AbortHandle {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            aborted: AtomicBool::new(false),
            read_waker: AtomicWaker::new(),
            write_waker: AtomicWaker::new(),
        })
    }

    pub(super) fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.read_waker.wake();
        self.write_waker.wake();
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

pub(super) struct KillableRead<R> {
    pub(super) inner: R,
    pub(super) abort: Arc<AbortHandle>,
}

impl<R: AsyncRead + Unpin> AsyncRead for KillableRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Ok(()));
        }
        self.abort.read_waker.register(cx.waker());
        if self.abort.is_aborted() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

pub(super) struct KillableWrite<W> {
    pub(super) inner: W,
    pub(super) abort: Arc<AbortHandle>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for KillableWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        self.abort.write_waker.register(cx.waker());
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.abort.is_aborted() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "connection kicked",
            )));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub(super) fn map_activation_error(
    err: ActivationError,
) -> (&'static str, &'static str, &'static str) {
    match err {
        ActivationError::Frozen => ("token_frozen", "token_frozen", "activation token is frozen"),
        ActivationError::Expired => (
            "token_expired",
            "token_expired",
            "activation token has expired",
        ),
        ActivationError::Exhausted => (
            "token_exhausted",
            "token_exhausted",
            "activation token has reached max uses",
        ),
        ActivationError::Unauthorized
        | ActivationError::NotActivationToken
        | ActivationError::PersistenceFailed(_) => (
            "unauthorized",
            "unauthorized",
            "worker activation authentication failed",
        ),
    }
}

pub(super) async fn write_welcome_err<W: AsyncWrite + Unpin>(
    writer: &mut W,
    worker_id: Option<String>,
    error: &str,
    message: &str,
) {
    let _ = write_welcome(
        writer,
        Welcome {
            msg_type: "welcome".to_string(),
            ok: false,
            proto: Some(FLEET_PROTO_VERSION),
            role: None,
            worker_id,
            heartbeat_secs: None,
            server: None,
            error: Some(error.to_string()),
            message: Some(with_hint(message)),
        },
    )
    .await;
}

pub(super) async fn wait_for_kill_signal(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

pub(super) fn is_denied_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("permission denied") || lower.contains("refused")
}

pub(super) async fn write_welcome<W: AsyncWrite + Unpin>(
    writer: &mut W,
    welcome: Welcome,
) -> Result<()> {
    write_json_line(writer, &welcome).await
}

pub(super) async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}
