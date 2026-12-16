//! U2 runtime-mutable server settings, persisted as sparse overrides in `settings.json`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, bail};
use harness_core::private_file::{
    RenameMode, WriteStage, create_private_dir_all, write_private_atomic,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::admin::recording::ShellRecording;
use crate::fleet::tokens::{MAX_TOKEN_TTL_SECS, MIN_TOKEN_TTL_SECS};
use crate::profile::{ProfileDefaults, SecurityProfile};
use crate::telegram::config::TelegramRuntimeSettings;

pub const SETTINGS_FILE_NAME: &str = "settings.json";
pub const MAX_STEP_UP_TTL_SECS: u64 = 12 * 3600;
const MAX_ACP_LIMIT: usize = 256;
const MAX_RETENTION_DAYS: u32 = 3650;

/// Names of all settings and whether a change only applies after a restart.
const FIELDS: [(&str, bool); 9] = [
    ("profile", true),
    ("require_worker_approval", false),
    ("disable_legacy_worker_token", false),
    ("admin_agent_autoapprove", false),
    ("max_acp", true),
    ("step_up_ttl_secs", false),
    ("shell_recording", false),
    ("audit_retention_days", false),
    ("default_token_ttl_secs", false),
];

/// Effective settings of the running server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerSettings {
    pub profile: Option<SecurityProfile>,
    pub require_worker_approval: bool,
    pub disable_legacy_worker_token: bool,
    pub admin_agent_autoapprove: bool,
    pub max_acp: usize,
    /// `0` disables step-up re-authentication. Browser sessions are gone (bearer requests are
    /// always fresh), but the setting and its Internet-profile floor are kept as a policy
    /// invariant and for settings-file compatibility.
    pub step_up_ttl_secs: u64,
    pub shell_recording: ShellRecording,
    /// Rotated audit files older than this are deleted (`0` = size rotation only).
    pub audit_retention_days: u32,
    /// TTL applied when token creation omits `ttl_secs` (`0` = a TTL must be given).
    pub default_token_ttl_secs: u64,
    /// Non-secret Telegram Bot bridge runtime overrides (never contains tokens/secrets).
    #[serde(default, skip_serializing_if = "TelegramRuntimeSettings::is_empty")]
    pub telegram: TelegramRuntimeSettings,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            profile: None,
            require_worker_approval: false,
            disable_legacy_worker_token: false,
            admin_agent_autoapprove: false,
            max_acp: 8,
            step_up_ttl_secs: ProfileDefaults::UNPROFILED.step_up_ttl_secs,
            shell_recording: ShellRecording::Optional,
            audit_retention_days: 0,
            default_token_ttl_secs: 0,
            telegram: TelegramRuntimeSettings::default(),
        }
    }
}

/// A partial update; also the on-disk format of `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<SecurityProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_worker_approval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_legacy_worker_token: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_agent_autoapprove: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_acp: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_up_ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell_recording: Option<ShellRecording>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_retention_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_token_ttl_secs: Option<u64>,
    /// Non-secret Telegram Bot bridge runtime overrides (never contains tokens/secrets).
    #[serde(default, skip_serializing_if = "TelegramRuntimeSettings::is_empty")]
    pub telegram: TelegramRuntimeSettings,
}

impl SettingsPatch {
    fn validate(&self) -> anyhow::Result<()> {
        if self
            .max_acp
            .is_some_and(|v| !(1..=MAX_ACP_LIMIT).contains(&v))
        {
            bail!("max_acp must be between 1 and {MAX_ACP_LIMIT}");
        }
        if self
            .step_up_ttl_secs
            .is_some_and(|v| v > MAX_STEP_UP_TTL_SECS)
        {
            bail!("step_up_ttl_secs must be 0 (disabled) or at most {MAX_STEP_UP_TTL_SECS}");
        }
        if self
            .audit_retention_days
            .is_some_and(|v| v > MAX_RETENTION_DAYS)
        {
            bail!("audit_retention_days must be at most {MAX_RETENTION_DAYS}");
        }
        if self
            .default_token_ttl_secs
            .is_some_and(|v| v != 0 && !(MIN_TOKEN_TTL_SECS..=MAX_TOKEN_TTL_SECS).contains(&v))
        {
            bail!(
                "default_token_ttl_secs must be 0 or between {MIN_TOKEN_TTL_SECS} and {MAX_TOKEN_TTL_SECS}"
            );
        }
        self.telegram.validate()?;
        Ok(())
    }

    /// Overlays the set fields of `newer` on `self`.
    fn merge(&mut self, newer: &Self) {
        macro_rules! take {
            ($($f:ident),*) => {$( if newer.$f.is_some() { self.$f = newer.$f; } )*};
        }
        take!(
            profile,
            require_worker_approval,
            disable_legacy_worker_token,
            admin_agent_autoapprove,
            max_acp,
            step_up_ttl_secs,
            shell_recording,
            audit_retention_days,
            default_token_ttl_secs
        );
        self.telegram.merge(&newer.telegram);
    }

    /// Applies the fields that take effect without a restart.
    fn apply_live(&self, s: &mut ServerSettings) {
        macro_rules! set {
            ($($f:ident),*) => {$( if let Some(v) = self.$f { s.$f = v; } )*};
        }
        set!(
            require_worker_approval,
            disable_legacy_worker_token,
            admin_agent_autoapprove,
            step_up_ttl_secs,
            shell_recording,
            audit_retention_days,
            default_token_ttl_secs
        );
        s.telegram.merge(&self.telegram);
    }
}

/// Profile invariants that neither the CLI, the config file nor the Admin API may weaken.
pub fn check_profile_invariants(s: &ServerSettings) -> anyhow::Result<()> {
    if s.profile != Some(SecurityProfile::Internet) {
        return Ok(());
    }
    if !s.require_worker_approval {
        bail!(
            "profile internet requires require_worker_approval=true; use profile lan to relax it"
        );
    }
    if !s.disable_legacy_worker_token {
        bail!(
            "profile internet requires disable_legacy_worker_token=true; enroll workers with activation tokens or use profile lan"
        );
    }
    if s.step_up_ttl_secs == 0 {
        bail!("profile internet requires step-up; set step_up_ttl_secs above 0");
    }
    Ok(())
}

fn recording_rank(r: ShellRecording) -> u8 {
    match r {
        ShellRecording::Off => 0,
        ShellRecording::Optional => 1,
        ShellRecording::Required => 2,
    }
}

/// Names of the settings whose change from `old` to `new` lowers security.
pub fn lowered_fields(old: &ServerSettings, new: &ServerSettings) -> Vec<&'static str> {
    // `0` means "disabled / keep forever", i.e. the largest value.
    let unbounded = |v: u64| if v == 0 { u64::MAX } else { v };
    let checks = [
        (
            "profile",
            SecurityProfile::rank(new.profile) < SecurityProfile::rank(old.profile),
        ),
        (
            "require_worker_approval",
            old.require_worker_approval && !new.require_worker_approval,
        ),
        (
            "disable_legacy_worker_token",
            old.disable_legacy_worker_token && !new.disable_legacy_worker_token,
        ),
        (
            "admin_agent_autoapprove",
            !old.admin_agent_autoapprove && new.admin_agent_autoapprove,
        ),
        (
            "step_up_ttl_secs",
            unbounded(new.step_up_ttl_secs) > unbounded(old.step_up_ttl_secs),
        ),
        (
            "shell_recording",
            recording_rank(new.shell_recording) < recording_rank(old.shell_recording),
        ),
        (
            "audit_retention_days",
            unbounded(new.audit_retention_days.into()) < unbounded(old.audit_retention_days.into()),
        ),
        (
            "default_token_ttl_secs",
            new.default_token_ttl_secs > old.default_token_ttl_secs,
        ),
    ];
    checks
        .into_iter()
        .filter_map(|(name, lowered)| lowered.then_some(name))
        .collect()
}

/// Startup facts that restrict which settings may be chosen.
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeContext {
    pub tls: bool,
    pub loopback_only: bool,
    pub legacy_worker_token_configured: bool,
}

#[derive(Debug)]
pub enum SettingsError {
    Invalid(String),
    StepUpRequired(Vec<&'static str>),
    Persist(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub lowered: Vec<&'static str>,
    pub step_up_ttl_changed: bool,
}

#[derive(Default)]
struct Inner {
    current: ServerSettings,
    overrides: SettingsPatch,
    path: Option<PathBuf>,
    context: RuntimeContext,
}

#[derive(Default)]
pub struct SettingsStore {
    inner: RwLock<Inner>,
}

impl SettingsStore {
    pub fn new(current: ServerSettings) -> Self {
        Self {
            inner: RwLock::new(Inner {
                current,
                ..Inner::default()
            }),
        }
    }

    /// Installs the resolved startup settings and where later changes are persisted.
    pub fn install(
        &self,
        current: ServerSettings,
        overrides: SettingsPatch,
        path: Option<PathBuf>,
        context: RuntimeContext,
    ) {
        *self.inner.write().expect("settings lock poisoned") = Inner {
            current,
            overrides,
            path,
            context,
        };
    }

    pub fn get(&self) -> ServerSettings {
        self.inner
            .read()
            .expect("settings lock poisoned")
            .current
            .clone()
    }

    /// Persists non-secret Telegram runtime settings into `settings.json` (never secrets).
    pub fn update_telegram(&self, telegram: TelegramRuntimeSettings) -> Result<(), SettingsError> {
        telegram
            .validate()
            .map_err(|e| SettingsError::Invalid(format!("{e:#}")))?;
        let mut inner = self.inner.write().expect("settings lock poisoned");
        let mut overrides = inner.overrides.clone();
        overrides.telegram.merge(&telegram);
        if let Some(path) = inner.path.as_deref() {
            save_overrides(path, &overrides)
                .map_err(|e| SettingsError::Persist(format!("{e:#}")))?;
        }
        inner.overrides = overrides;
        inner.current.telegram.merge(&telegram);
        Ok(())
    }

    /// Seeds a value from the admin server configuration (not persisted).
    pub fn seed(&self, f: impl FnOnce(&mut ServerSettings)) {
        f(&mut self.inner.write().expect("settings lock poisoned").current);
    }

    /// Whether a newly activating worker needs approval, honouring a per-token override
    /// (which the `internet` profile does not allow to relax the requirement).
    pub fn worker_approval_required(&self, token_override: Option<bool>) -> bool {
        let s = self.get();
        if s.profile == Some(SecurityProfile::Internet) {
            return true;
        }
        token_override.unwrap_or(s.require_worker_approval)
    }

    /// Validates, persists and applies `patch` atomically. Changes that lower security need
    /// `step_up_fresh`.
    pub fn apply(
        &self,
        patch: SettingsPatch,
        step_up_fresh: bool,
    ) -> Result<ApplyOutcome, SettingsError> {
        let invalid = |e: anyhow::Error| SettingsError::Invalid(format!("{e:#}"));
        patch.validate().map_err(invalid)?;
        let mut inner = self.inner.write().expect("settings lock poisoned");
        let current = inner.current.clone();
        let context = inner.context;

        let mut live = current.clone();
        patch.apply_live(&mut live);
        check_profile_invariants(&live).map_err(invalid)?;

        let mut overrides = inner.overrides.clone();
        // What the server will look like once restart-only changes are in effect.
        let mut projected = live.clone();
        if let Some(profile) = patch.profile
            && Some(profile) != current.profile
        {
            let defaults = profile.defaults();
            // A new profile starts from its own defaults.
            overrides.require_worker_approval = None;
            overrides.disable_legacy_worker_token = None;
            overrides.step_up_ttl_secs = None;
            overrides.admin_agent_autoapprove = None;
            projected.profile = Some(profile);
            projected.require_worker_approval = patch
                .require_worker_approval
                .unwrap_or(defaults.require_worker_approval);
            projected.disable_legacy_worker_token = patch
                .disable_legacy_worker_token
                .unwrap_or(defaults.disable_legacy_worker_token);
            projected.step_up_ttl_secs =
                patch.step_up_ttl_secs.unwrap_or(defaults.step_up_ttl_secs);
            check_profile_invariants(&projected).map_err(invalid)?;
            // Refuse combinations that would make the next start fail.
            if defaults.loopback_only && !context.loopback_only {
                return Err(SettingsError::Invalid(format!(
                    "profile {} needs loopback binds; restart with --listen/--admin-listen on 127.0.0.1 first",
                    profile.as_str()
                )));
            }
            if defaults.tls_required && !context.tls && !context.loopback_only {
                return Err(SettingsError::Invalid(format!(
                    "profile {} needs TLS; configure --tls-cert/--tls-key first",
                    profile.as_str()
                )));
            }
            if projected.disable_legacy_worker_token && context.legacy_worker_token_configured {
                return Err(SettingsError::Invalid(format!(
                    "profile {} disables the legacy worker token; remove --worker-token first",
                    profile.as_str()
                )));
            }
        }

        let mut lowered = lowered_fields(&current, &live);
        for name in lowered_fields(&current, &projected) {
            if !lowered.contains(&name) {
                lowered.push(name);
            }
        }
        if !lowered.is_empty() && !step_up_fresh {
            return Err(SettingsError::StepUpRequired(lowered));
        }

        overrides.merge(&patch);
        // Never persist something that would make the pending profile refuse to start.
        if overrides.profile == Some(SecurityProfile::Internet)
            && (overrides.require_worker_approval == Some(false)
                || overrides.disable_legacy_worker_token == Some(false)
                || overrides.step_up_ttl_secs == Some(0))
        {
            return Err(SettingsError::Invalid(
                "the pending internet profile does not allow this; keep approval, step-up and legacy-token blocking enabled or change the profile first"
                    .to_string(),
            ));
        }
        if let Some(path) = inner.path.as_deref() {
            save_overrides(path, &overrides)
                .map_err(|e| SettingsError::Persist(format!("{e:#}")))?;
        }
        let step_up_ttl_changed = current.step_up_ttl_secs != live.step_up_ttl_secs;
        inner.overrides = overrides;
        inner.current = live;
        Ok(ApplyOutcome {
            lowered,
            step_up_ttl_changed,
        })
    }

    /// JSON body of `GET /api/settings`.
    pub fn view(&self) -> Value {
        let inner = self.inner.read().expect("settings lock poisoned");
        let mut pending = serde_json::Map::new();
        if let Some(p) = inner.overrides.profile
            && Some(p) != inner.current.profile
        {
            pending.insert("profile".to_string(), json!(p));
        }
        if let Some(n) = inner.overrides.max_acp
            && n != inner.current.max_acp
        {
            pending.insert("max_acp".to_string(), json!(n));
        }
        let fields: serde_json::Map<String, Value> = FIELDS
            .iter()
            .map(|(name, restart)| (name.to_string(), json!({ "restart_required": restart })))
            .collect();
        json!({
            "settings": inner.current,
            "restart_required": pending.keys().collect::<Vec<_>>(),
            "pending": pending,
            "fields": fields,
            "persisted": inner.path.is_some(),
        })
    }
}

/// `settings.json` next to the token store.
pub fn settings_path_for(token_store: &Path) -> PathBuf {
    token_store.with_file_name(SETTINGS_FILE_NAME)
}

/// Loads persisted overrides; a missing file means none.
pub fn load_overrides(path: &Path) -> anyhow::Result<SettingsPatch> {
    if !path.exists() {
        return Ok(SettingsPatch::default());
    }
    ensure_private_file(path)?;
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let patch: SettingsPatch = serde_json::from_str(&raw)
        .with_context(|| format!("invalid settings file {}; fix or delete it", path.display()))?;
    patch.validate()?;
    Ok(patch)
}

/// Refuses group/world accessible files holding security settings or secrets.
pub fn ensure_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .with_context(|| format!("failed to stat {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} has insecure permissions {:04o}; run `chmod 600 {}`",
                path.display(),
                mode & 0o777,
                path.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn save_overrides(path: &Path, overrides: &SettingsPatch) -> anyhow::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{SETTINGS_FILE_NAME}.tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut bytes = serde_json::to_vec_pretty(overrides)?;
    bytes.push(b'\n');
    write_private_atomic(path, &tmp, &bytes, RenameMode::CloseFirst)
        .map_err(|(stage, err)| {
            let _ = std::fs::remove_file(&tmp);
            let err = anyhow::Error::new(err);
            if stage == WriteStage::Open {
                err.context(format!("failed to create {}", tmp.display()))
            } else {
                err
            }
        })
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Creates `path` (which must not exist) with mode 0600 and writes `bytes`.
pub fn write_new_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(v: Value) -> SettingsPatch {
        serde_json::from_value(v).unwrap()
    }

    fn store_at(path: &Path, current: ServerSettings) -> SettingsStore {
        let store = SettingsStore::default();
        store.install(
            current,
            SettingsPatch::default(),
            Some(path.to_path_buf()),
            RuntimeContext {
                loopback_only: true,
                ..RuntimeContext::default()
            },
        );
        store
    }

    #[test]
    fn lowering_needs_step_up_and_raising_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let store = store_at(&path, ServerSettings::default());

        let raised = store
            .apply(
                patch(json!({ "require_worker_approval": true, "step_up_ttl_secs": 60 })),
                false,
            )
            .unwrap();
        assert!(raised.lowered.is_empty());
        assert!(raised.step_up_ttl_changed);

        for lowering in [
            json!({ "require_worker_approval": false }),
            json!({ "admin_agent_autoapprove": true }),
            json!({ "step_up_ttl_secs": 600 }),
            json!({ "step_up_ttl_secs": 0 }),
            json!({ "shell_recording": "off" }),
            json!({ "audit_retention_days": 7 }),
            json!({ "default_token_ttl_secs": 3600 }),
            json!({ "profile": "dev" }),
        ] {
            let before = store.get();
            let err = store.apply(patch(lowering.clone()), false).unwrap_err();
            assert!(
                matches!(err, SettingsError::StepUpRequired(_)),
                "{lowering}: {err:?}"
            );
            assert_eq!(store.get(), before);
        }
        let ok = store
            .apply(patch(json!({ "require_worker_approval": false })), true)
            .unwrap();
        assert_eq!(ok.lowered, vec!["require_worker_approval"]);
    }

    #[test]
    fn persists_sparse_private_file_and_marks_restart_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE_NAME);
        let store = store_at(&path, ServerSettings::default());
        store
            .apply(
                patch(json!({ "max_acp": 3, "shell_recording": "required" })),
                false,
            )
            .unwrap();
        // max_acp waits for a restart; recording applies immediately.
        assert_eq!(store.get().max_acp, 8);
        assert_eq!(store.get().shell_recording, ShellRecording::Required);
        let view = store.view();
        assert_eq!(view["restart_required"], json!(["max_acp"]));
        assert_eq!(view["pending"]["max_acp"], 3);
        assert_eq!(view["fields"]["profile"]["restart_required"], true);

        let loaded = load_overrides(&path).unwrap();
        assert_eq!(loaded.max_acp, Some(3));
        assert_eq!(loaded.require_worker_approval, None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_overrides(&path).is_err());
        }
    }

    #[test]
    fn pending_internet_profile_is_not_undermined_by_later_patches() {
        let store = SettingsStore::default();
        store.install(
            ServerSettings::default(),
            SettingsPatch::default(),
            None,
            RuntimeContext {
                loopback_only: true,
                ..RuntimeContext::default()
            },
        );
        store
            .apply(patch(json!({ "profile": "internet" })), false)
            .unwrap();
        assert!(matches!(
            store.apply(patch(json!({ "step_up_ttl_secs": 0 })), true),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn internet_invariants_cannot_be_weakened() {
        let current = ServerSettings {
            profile: Some(SecurityProfile::Internet),
            require_worker_approval: true,
            disable_legacy_worker_token: true,
            ..ServerSettings::default()
        };
        let store = SettingsStore::new(current);
        for bad in [
            json!({ "require_worker_approval": false }),
            json!({ "disable_legacy_worker_token": false }),
            json!({ "step_up_ttl_secs": 0 }),
        ] {
            assert!(matches!(
                store.apply(patch(bad), true),
                Err(SettingsError::Invalid(_))
            ));
        }
        assert!(store.worker_approval_required(None));
        assert!(store.worker_approval_required(Some(false)));
        assert!(matches!(
            store.apply(patch(json!({ "max_acp": 0 })), true),
            Err(SettingsError::Invalid(_))
        ));
    }
}
