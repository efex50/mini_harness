use super::*;

/// Runtime-mutable settings controlled by the admin panel for a managed worker (U3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedWorkerSettings {
    #[serde(default = "managed_settings_version")]
    pub version: u32,
    pub permission: PermissionMode,
    pub allow_remote_shell: bool,
    pub allow_remote_upload: bool,
    pub allow_remote_control: bool,
    pub max_tasks: usize,
    #[serde(default)]
    pub tags: Vec<String>,
}

pub(super) fn managed_settings_version() -> u32 {
    1
}

impl ManagedWorkerSettings {
    pub fn from_config(cfg: &WorkerConfig) -> Self {
        Self {
            version: 1,
            permission: cfg.permission,
            allow_remote_shell: cfg.allow_remote_shell,
            allow_remote_upload: cfg.allow_remote_upload,
            allow_remote_control: cfg.allow_remote_control,
            max_tasks: cfg.max_tasks,
            tags: cfg.tags.clone(),
        }
    }

    pub fn apply_to(&mut self, cfg: &mut WorkerConfig) {
        self.permission = clamp_permission(self.permission, cfg.max_permission);
        cfg.permission = self.permission;
        cfg.allow_remote_shell = self.allow_remote_shell;
        cfg.allow_remote_upload = self.allow_remote_upload;
        cfg.allow_remote_control = self.allow_remote_control;
        cfg.max_tasks = self.max_tasks.clamp(1, MAX_MANAGED_TASKS);
        cfg.tags = self.tags.clone();
    }
}

pub(super) const MAX_MANAGED_TASKS: usize = 64;
pub(super) const MANAGED_MAX_TAGS: usize = 32;
pub(super) const MANAGED_MAX_TAG_LEN: usize = 64;

pub(super) fn permission_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::AutoRead => 1,
        PermissionMode::Plan => 2,
        PermissionMode::Ask => 3,
        PermissionMode::AutoAll => 4,
    }
}

pub(super) fn clamp_permission(mode: PermissionMode, ceiling: PermissionMode) -> PermissionMode {
    if permission_rank(mode) > permission_rank(ceiling) {
        ceiling
    } else {
        mode
    }
}

pub(super) fn validate_managed_tags(tags: &[String]) -> Result<(), String> {
    if tags.len() > MANAGED_MAX_TAGS {
        return Err(format!("at most {MANAGED_MAX_TAGS} tags are allowed"));
    }
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty()
            || tag.chars().count() > MANAGED_MAX_TAG_LEN
            || !tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        {
            return Err(format!(
                "invalid tag {tag} (1-{MANAGED_MAX_TAG_LEN} chars of [A-Za-z0-9._:-])"
            ));
        }
    }
    Ok(())
}

pub(super) fn set_private_mode(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Loads a persisted managed settings file (a missing file yields None).
pub fn load_managed_settings(path: &Path) -> anyhow::Result<Option<ManagedWorkerSettings>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let settings: ManagedWorkerSettings = serde_json::from_str(&raw)
        .with_context(|| format!("invalid managed settings JSON in {}", path.display()))?;
    Ok(Some(settings))
}

/// Atomically writes managed settings with mode 0600 and a 0700 parent directory.
pub fn save_managed_settings(path: &Path, settings: &ManagedWorkerSettings) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) =
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            {
                eprintln!(
                    "[worker] failed to set permissions on {}: {err}",
                    parent.display()
                );
            }
        }
    }
    let json = serde_json::to_vec_pretty(settings)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worker-managed.json"),
        std::process::id(),
        random_hex(6)
    ));
    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        set_private_mode(&tmp)?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

pub(super) fn apply_managed_file(cfg: &mut WorkerConfig) {
    let Some(path) = cfg.managed_config_file.clone() else {
        return;
    };
    match load_managed_settings(&path) {
        Ok(Some(mut settings)) => settings.apply_to(cfg),
        Ok(None) => {}
        Err(err) => {
            eprintln!(
                "[worker] warning: ignoring managed config {}: {err:#}",
                path.display()
            );
        }
    }
}

pub(super) fn remove_activation_token_file(cfg: &WorkerConfig, log: &WorkerLog) {
    let Some(path) = cfg.activation_token_file.as_deref() else {
        return;
    };
    match std::fs::remove_file(path) {
        Ok(()) => {
            let msg = "deleted activation token file after successful enrollment".to_string();
            eprintln!("[worker] {msg}");
            log.push("info", msg);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            let msg = format!(
                "failed to delete activation token file {}: {err}",
                path.display()
            );
            eprintln!("[worker] {msg}");
            log.push("warn", msg);
        }
    }
}

pub(super) fn read_hostname_raw() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = std::env::var("HOSTNAME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("worker-{}", std::process::id())
}

/// Returns a sanitized default fleet worker ID derived from the host's hostname.
pub fn default_worker_id() -> String {
    let raw = read_hostname_raw();
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let trimmed = sanitized.trim_matches('-').to_string();
    if trimmed.is_empty() || validate_worker_id(&trimmed).is_err() {
        format!("worker-{}", std::process::id())
    } else {
        trimmed
    }
}

/// Canonical tool names compiled into a worker-lite build (strictly a subset of
/// [`harness_core::tools::CORE_WORKSPACE_TOOLS`] filtered to [`WorkspaceSurface::FleetWorker`]).
pub(super) fn compiled_worker_tools_lite() -> Vec<&'static str> {
    workspace_tool_names(WorkspaceSurface::FleetWorker).collect()
}

/// Canonical tool names compiled into an ACP-enabled worker build.
#[cfg(feature = "acp")]
pub(super) fn compiled_worker_tools_with_acp() -> Vec<&'static str> {
    use harness_agent::tools::{AGENT_TOOL_DESCRIPTORS, CORE_WORKSPACE_TOOLS};

    let mut tools = compiled_worker_tools_lite();
    for descriptor in AGENT_TOOL_DESCRIPTORS
        .iter()
        .filter(|desc| !desc.is_extra())
    {
        let name = descriptor.name;
        if !CORE_WORKSPACE_TOOLS.contains(&name) && !tools.contains(&name) {
            tools.push(name);
        }
    }
    tools
}

/// Canonical tool names compiled into this worker build, in catalog order.
pub(super) fn compiled_worker_tools() -> Vec<&'static str> {
    #[cfg(feature = "acp")]
    {
        compiled_worker_tools_with_acp()
    }
    #[cfg(not(feature = "acp"))]
    {
        compiled_worker_tools_lite()
    }
}

pub(super) fn advertised_tools_from<'a>(
    compiled: impl IntoIterator<Item = &'a str>,
    allow_tools: Option<&[String]>,
) -> Vec<String> {
    let compiled: Vec<&'a str> = compiled.into_iter().collect();
    match allow_tools {
        Some(allowed) => compiled
            .into_iter()
            .filter(|name| allowed.iter().any(|a| a == *name))
            .map(str::to_string)
            .collect(),
        None => {
            let default_tools = Toolset::Worker.tool_names();
            compiled
                .into_iter()
                .filter(|name| default_tools.contains(name))
                .map(str::to_string)
                .collect()
        }
    }
}

pub(super) fn advertised_tools(cfg: &WorkerConfig) -> Vec<String> {
    advertised_tools_from(compiled_worker_tools(), cfg.allow_tools.as_deref())
}

/// Agent backends installed on this host.
#[cfg(feature = "acp")]
pub(super) fn installed_backends() -> Vec<String> {
    harness_agent::backends::primary_backends()
        .into_iter()
        .map(|provider| provider.id())
        .filter(|id| harness_agent::tools::roles::backend_command_installed(id))
        .map(str::to_string)
        .collect()
}

#[cfg(not(feature = "acp"))]
pub(super) fn installed_backends() -> Vec<String> {
    Vec::new()
}

pub(super) fn effective_allowed_tools(cfg: &WorkerConfig) -> Vec<String> {
    advertised_tools(cfg)
}
