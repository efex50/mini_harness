//! Process-wide diagnostics handle shared by the CLI entry points and the REPL.

use std::sync::OnceLock;

use harness_diag::{CAPTURE_ENV, DEFAULT_CAPTURE, DiagConfig};

pub use harness_diag::Diag;

static DIAG: OnceLock<Option<Diag>> = OnceLock::new();

/// Installs diagnostics once. Stays `None` if another global subscriber already exists.
pub fn init_global() -> Option<Diag> {
    DIAG.get_or_init(|| {
        let diag = harness_diag::init(DiagConfig::from_env_or_default()).ok()?;
        if let Ok(spec) = std::env::var(CAPTURE_ENV)
            && let Err(err) = DiagConfig::check_capture(&spec)
        {
            eprintln!("warning: ignoring {CAPTURE_ENV}, using `{DEFAULT_CAPTURE}`: {err:#}");
        }
        Some(diag)
    })
    .clone()
}

/// The handle installed by [`init_global`], if any.
pub fn global_diag() -> Option<Diag> {
    DIAG.get().cloned().flatten()
}
