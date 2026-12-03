//! `tracing` diagnostics: a redacting layer feeding a bounded in-memory ring with live broadcast.
//!
//! This is the only workspace crate that depends on `tracing-subscriber`; other crates use the
//! `tracing` facade. Nothing here writes to stdout or stderr.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod layer;
mod panic;
mod record;
#[cfg(unix)]
pub mod stdio_guard;
mod store;

use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, anyhow, bail};
use tracing_subscriber::Registry;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::reload;

pub use layer::LogLayer;
pub use panic::install_panic_hook;
pub use record::{ExportFmt, LogLevel, LogQuery, LogRecord, LogStats};
pub use store::LogStore;

/// Environment variable overriding the capture filter.
pub const CAPTURE_ENV: &str = "MINI_HARNESS_LOG";

/// Capture filter used when none is configured.
pub const DEFAULT_CAPTURE: &str = "info,mh=debug";

#[derive(Debug, Clone)]
pub struct DiagConfig {
    /// Comma-separated `Targets` spec, e.g. `info,mh=debug`.
    pub capture: String,
    /// Maximum records retained in the ring.
    pub ring_records: usize,
    /// Approximate maximum bytes retained in the ring.
    pub ring_bytes: usize,
    /// Maximum bytes of a message or field value.
    pub msg_max: usize,
    /// Capacity of the live subscription channel.
    pub broadcast_cap: usize,
}

impl Default for DiagConfig {
    fn default() -> Self {
        Self {
            capture: DEFAULT_CAPTURE.to_string(),
            ring_records: 10_000,
            ring_bytes: 4 * 1024 * 1024,
            msg_max: 8 * 1024,
            broadcast_cap: 1024,
        }
    }
}

impl DiagConfig {
    /// Defaults, with the capture spec taken from [`CAPTURE_ENV`] when it is valid.
    pub fn from_env_or_default() -> Self {
        let mut cfg = Self::default();
        if let Ok(spec) = std::env::var(CAPTURE_ENV)
            && parse_capture(&spec).is_ok()
        {
            cfg.capture = spec;
        }
        cfg
    }

    /// Why `spec` would be rejected as a capture filter, if it would.
    pub fn check_capture(spec: &str) -> anyhow::Result<()> {
        parse_capture(spec).map(drop)
    }
}

fn parse_capture(spec: &str) -> anyhow::Result<(Targets, String)> {
    let normalized = spec
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    if normalized.is_empty() {
        bail!("empty capture spec (use for example `{DEFAULT_CAPTURE}`)");
    }
    let targets = Targets::from_str(&normalized).with_context(|| {
        format!(
            "invalid capture spec `{spec}` (use `level` or `target=level` entries separated by \
             commas, with level trace|debug|info|warn|error|off, e.g. `{DEFAULT_CAPTURE}`)"
        )
    })?;
    Ok((targets, normalized))
}

/// Changes the capture filter at runtime.
#[derive(Clone)]
pub struct CaptureHandle {
    handle: reload::Handle<Targets, Registry>,
    current: Arc<Mutex<String>>,
}

impl CaptureHandle {
    /// Replaces the filter. The previous filter stays active if `spec` is invalid.
    pub fn set(&self, spec: &str) -> anyhow::Result<()> {
        let (targets, normalized) = parse_capture(spec)?;
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        self.handle
            .reload(targets)
            .map_err(|e| anyhow!("capture filter is no longer installed: {e}"))?;
        *current = normalized;
        Ok(())
    }

    pub fn current(&self) -> String {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Handles for an installed (or built) diagnostics pipeline.
#[derive(Clone)]
pub struct Diag {
    pub store: LogStore,
    pub capture: CaptureHandle,
}

/// Builds the filter + log layer stack without touching global state.
///
/// Compose it with `tracing_subscriber::registry().with(layer)`. The returned [`Diag`] only works
/// while that subscriber is alive. The capture filter applies to the whole subscriber.
pub fn build_layer(
    cfg: DiagConfig,
) -> anyhow::Result<(impl Layer<Registry> + Send + Sync + 'static, Diag)> {
    let (targets, normalized) = parse_capture(&cfg.capture)?;
    let (filter, handle) = reload::Layer::new(targets);
    let store = LogStore::new(&cfg);
    let layer = filter.and_then(LogLayer::new(store.clone()));
    let capture = CaptureHandle {
        handle,
        current: Arc::new(Mutex::new(normalized)),
    };
    Ok((layer, Diag { store, capture }))
}

/// Installs diagnostics as the process-wide subscriber. Fails if one is already installed.
pub fn init(cfg: DiagConfig) -> anyhow::Result<Diag> {
    let (layer, diag) = build_layer(cfg)?;
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer)).map_err(
        |_| {
            anyhow!(
                "a global tracing subscriber is already installed (call harness_diag::init once \
                 per process and reuse the returned Diag)"
            )
        },
    )?;
    Ok(diag)
}

#[cfg(test)]
mod tests;
