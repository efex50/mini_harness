//! Auto-update: build from the source checkout or install a verified binary, swap it in
//! atomically, restart the user services and tell the initiator once the server is back.
//!
//! Only humans (CLI, Telegram private Admin DM with step-up, bearer Admin API) or an approved
//! Main Agent `update_request` can start an update; the source repository path always comes
//! from [`UpdateConfig`], never from model arguments. The heavy lifting runs in a detached
//! `systemd-run --user` unit (`mini_harness update apply --job <file>`) so that restarting the
//! server cannot kill it.

pub mod apply;
pub mod pending;
pub mod swap;
pub mod verify;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use apply::{
    UpdateJob, build_version_info, run_apply_job, set_build_identity, short_sha, source_head_state,
    spawn_detached_update, submit_update,
};
pub use pending::{
    PendingUpdate, RestartResume, RestartTriggerDecision, RestartTriggerState,
    consume_failed_update, consume_pending, consume_restart_resume, decide_post_restart_trigger,
    escape_data_close, failed_update_path, notify_after_restart, notify_after_restart_with_config,
    restart_resume_path, restart_trigger_state_path, write_failed_update, write_pending,
    write_restart_resume,
};
pub use swap::{atomic_swap_binary, rollback_binary};
pub use verify::{
    BinarySourceKind, sha256_file, sha256_hex, validate_binary_source, verify_elf64_host,
};

/// `[update]` table of `serve.toml`. Operator configuration only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    pub source_repo: String,
    pub git_remote: String,
    pub git_branch: String,
    pub allow_pull: bool,
    pub require_clean_tree_for_pull: bool,
    pub cargo_bin: Option<String>,
    /// Defaults to `~/.local/bin`.
    pub install_dir: Option<PathBuf>,
    pub services: Vec<String>,
    /// HTTPS prefixes a `binary` update may download from. Empty = no downloads.
    pub allowed_url_prefixes: Vec<String>,
    /// Directories a `binary` update may copy a local file from. Empty = no local files.
    pub allowed_local_dirs: Vec<PathBuf>,
    pub build_timeout_secs: u64,
    pub max_download_bytes: u64,
    /// Wake the Main Agent after a non-update server restart when prior session/handoff context
    /// exists or the binary changed (protected by one-shot state and crash-loop debounce).
    pub post_restart_trigger: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            source_repo: "/home/efe/projeler/mini_harness".to_string(),
            git_remote: "origin".to_string(),
            git_branch: "main".to_string(),
            allow_pull: true,
            require_clean_tree_for_pull: true,
            cargo_bin: None,
            install_dir: None,
            services: vec![
                "mini-harness-worker.service".to_string(),
                "mini-harness-serve.service".to_string(),
            ],
            allowed_url_prefixes: Vec::new(),
            allowed_local_dirs: Vec::new(),
            build_timeout_secs: 1800,
            max_download_bytes: 268_435_456,
            post_restart_trigger: true,
        }
    }
}

impl UpdateConfig {
    /// `install_dir`, or `~/.local/bin`.
    pub fn resolved_install_dir(&self) -> anyhow::Result<PathBuf> {
        if let Some(dir) = &self.install_dir {
            return Ok(dir.clone());
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("HOME is not set; configure [update] install_dir"))?;
        Ok(home.join(".local").join("bin"))
    }
}

/// What to install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateMode {
    /// Build `UpdateConfig::source_repo` (optionally after a fast-forward pull).
    ///
    /// `build_web` is a retired no-op: the browser UI no longer exists, so no frontend build
    /// ever runs. The field is still accepted (and defaulted) so job files and requests written
    /// by older builds keep decoding.
    Source {
        pull: bool,
        #[serde(default)]
        build_web: bool,
    },
    /// Install a prebuilt binary after SHA-256 and ELF verification.
    Binary {
        source: String,
        sha256: String,
        worker_lite_source: Option<String>,
        worker_lite_sha256: Option<String>,
    },
}

impl UpdateMode {
    /// One line for approval prompts and audit; never includes URL queries or fragments.
    pub fn summary(&self) -> String {
        match self {
            Self::Source { pull, .. } => format!("source build (pull={pull})"),
            Self::Binary {
                source,
                worker_lite_source,
                ..
            } => {
                let mut out = format!("binary from {}", verify::strip_query(source));
                if let Some(wl) = worker_lite_source {
                    out.push_str(&format!(" + worker-lite from {}", verify::strip_query(wl)));
                }
                out
            }
        }
    }
}

/// Who asked for the update (decides where the completion notice goes).
///
/// `Web` is a legacy record from the removed browser Admin UI: it is still decoded from old
/// job files but never created by this build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateInitiator {
    Cli,
    MainAgent { reply_chat_id: Option<i64> },
    Telegram { chat_id: i64, user_id: i64 },
    Web { actor: String },
}

impl UpdateInitiator {
    /// Telegram chat that should hear about the result, if any.
    pub fn reply_chat(&self) -> Option<i64> {
        match self {
            Self::Telegram { chat_id, .. } => Some(*chat_id),
            Self::MainAgent { reply_chat_id } => *reply_chat_id,
            Self::Cli | Self::Web { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests;
