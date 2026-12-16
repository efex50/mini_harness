//! Single source of truth for `HarnessSettings` metadata, surface allowlists, validation, and
//! JSON-preserving atomic updates.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use harness_core::fleet::redact::redact_secrets;
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    ACCOUNT_STRATEGIES, DEFAULT_COMPACT_TIMEOUT_SECS, DEFAULT_REPLAY_RESUME_CHARS,
    DEFAULT_REPLAY_SUBAGENT_CHARS, DEFAULT_SUBAGENT_MAX_POOL_SIZE,
    DEFAULT_SUBAGENT_MAX_SESSIONS_SERVED, DEFAULT_SUBAGENT_MAX_TIMEOUT_MS,
    DEFAULT_SUBAGENT_SESSION_TTL_SECS, HarnessSettings,
};
use crate::backends::selection::{settings_ids, settings_levels};
use crate::history::DEFAULT_COMPACT_STALE_TTL_SECS;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum byte length accepted for model identifier settings.
pub const MAX_MODEL_LEN: usize = 128;
/// Upper bound (7 days) for `compact_stale_ttl_secs` in UI editors.
pub const MAX_COMPACT_STALE_TTL_SECS: i64 = 604_800;
/// Step increment (5 minutes) enforced for `compact_stale_ttl_secs` in UI editors.
pub const COMPACT_STALE_TTL_STEP_SECS: i64 = 300;

const SKILLS_REPO_OPTIONS: &[&str] = &["ask", "on", "off"];
const ACCOUNT_ISOLATION_OPTIONS: &[&str] = &["dotfiles", "strict"];

const SURFACES_NONE: &[SettingSurface] = &[];
const SURFACES_CLI: &[SettingSurface] = &[SettingSurface::Cli];
const SURFACES_NEOVIM: &[SettingSurface] = &[SettingSurface::Neovim];
const SURFACES_NEOVIM_TG: &[SettingSurface] = &[SettingSurface::Neovim, SettingSurface::Telegram];
const SURFACES_CLI_NEOVIM_TG: &[SettingSurface] = &[
    SettingSurface::Cli,
    SettingSurface::Neovim,
    SettingSurface::Telegram,
];
const SURFACES_CLI_TG_ADMIN: &[SettingSurface] = &[
    SettingSurface::Cli,
    SettingSurface::Telegram,
    SettingSurface::AdminApi,
];
const SURFACES_ALL: &[SettingSurface] = &[
    SettingSurface::Cli,
    SettingSurface::Neovim,
    SettingSurface::Telegram,
    SettingSurface::AdminApi,
];

static BACKEND_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(settings_ids);
static REASONING_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(settings_levels);

/// User-facing surface that can list or mutate a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingSurface {
    Cli,
    Neovim,
    Telegram,
    AdminApi,
}

/// When a change to a setting takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingApplies {
    Live,
    NextSession,
    Restart,
}

/// Value domain and UI control kind for a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingKind {
    Bool,
    Enum { options: &'static [&'static str] },
    Int { min: i64, max: i64, step: i64 },
    Str { max_len: usize },
    Structured,
}

/// Default value reported in schema metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SettingDefault {
    Bool(bool),
    Int(u64),
    Str(&'static str),
    Unset,
}

/// How resetting a setting updates the underlying JSON object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetBehavior {
    RemoveKey,
    SetDefault,
}

/// Canonical metadata describing one `settings.json` key.
#[derive(Debug, Clone, Copy)]
pub struct SettingDescriptor {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: SettingKind,
    pub default: SettingDefault,
    pub reset: ResetBehavior,
    pub editable_surfaces: &'static [SettingSurface],
    pub human_only: bool,
    pub applies: SettingApplies,
    pub unset_sentinel: Option<&'static str>,
    pub ui_step_only: bool,
}

impl SettingDescriptor {
    /// Returns whether this setting is editable on `surface`.
    pub fn supports(&self, surface: SettingSurface) -> bool {
        self.editable_surfaces.contains(&surface)
    }

    /// Projects this descriptor into the 8-field Neovim wire contract if exposed on Neovim.
    pub fn ui_field_spec(&self) -> Option<UiFieldSpec> {
        if !self.supports(SettingSurface::Neovim) || matches!(self.kind, SettingKind::Structured) {
            return None;
        }
        Some(UiFieldSpec {
            key: self.key,
            section: self.section,
            label: self.label,
            help: self.help,
            kind: self.kind,
            default: self.default,
            applies: self.applies,
            read_only: false,
        })
    }

    /// Returns whether `raw` is a generic reset token (`default`, `reset`, or `clear`).
    pub fn is_reset_token(raw: &str) -> bool {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "default" | "reset" | "clear"
        )
    }
}

/// Wire projection sent to Neovim in `settings/get` (`schema` array).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct UiFieldSpec {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: SettingKind,
    pub default: SettingDefault,
    pub applies: SettingApplies,
    pub read_only: bool,
}

/// Validation failure returned by descriptor validation helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValidationError {
    Denied(String),
    Invalid(String),
}

impl fmt::Display for SettingValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(msg) | Self::Invalid(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SettingValidationError {}

/// Single descriptor table covering all 35 `HarnessSettings` fields plus UI-only `show_thoughts`.
pub static SETTINGS_DESCRIPTORS: LazyLock<Vec<SettingDescriptor>> = LazyLock::new(|| {
    vec![
        // --- Neovim UI keys (exact order of crates/client/src/nvim_bridge/settings.rs) ---
        SettingDescriptor {
            key: "default_backend",
            section: "Model",
            label: "Varsayılan backend",
            help: "Yeni oturumlarda kullanılacak backend.",
            kind: SettingKind::Enum {
                options: BACKEND_OPTIONS.as_slice(),
            },
            default: SettingDefault::Str("auto"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some("auto"),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "default_model",
            section: "Model",
            label: "Varsayılan model",
            help: "Boş bırakılırsa backend varsayılanı kullanılır.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Str(""),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "default_reasoning",
            section: "Model",
            label: "Varsayılan akıl yürütme",
            help: "Akıl yürütme seviyesi.",
            kind: SettingKind::Enum {
                options: REASONING_OPTIONS.as_slice(),
            },
            default: SettingDefault::Str("auto"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some("auto"),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "account_strategy",
            section: "Hesaplar",
            label: "Hesap seçme stratejisi",
            help: "Birden çok hesap varken hangisinin seçileceği.",
            kind: SettingKind::Enum {
                options: ACCOUNT_STRATEGIES,
            },
            default: SettingDefault::Str("cache_robin"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "show_thoughts",
            section: "Görünüm",
            label: "Düşünceleri göster",
            help: "Ajanın düşünce akışını transkriptte gösterir.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NEOVIM,
            human_only: false,
            applies: SettingApplies::Live,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "rtk_condense",
            section: "Görünüm",
            label: "Komut çıktısını sıkıştır (rtk)",
            help: "Basit shell komutlarının çıktısını rtk ile kısaltır.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::Live,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "native_compact",
            section: "Bağlam",
            label: "Yerel /compact",
            help: "Destekleyen backend'lerde ajanın kendi /compact komutunu kullanır.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::Live,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "compact_stale_ttl_secs",
            section: "Bağlam",
            label: "Eski oturum süresi (sn)",
            help: "Bu kadar boşta kalan oturum eski sayılır; 0 kapatır.",
            kind: SettingKind::Int {
                min: 0,
                max: MAX_COMPACT_STALE_TTL_SECS,
                step: COMPACT_STALE_TTL_STEP_SECS,
            },
            default: SettingDefault::Int(DEFAULT_COMPACT_STALE_TTL_SECS),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_ALL,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: true,
        },
        SettingDescriptor {
            key: "backend_switch_replay",
            section: "Bağlam",
            label: "Backend değişiminde geçmişi aktar",
            help: "Backend değişince önceki konuşmayı yeni oturuma aktarır.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(true),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "primer_enabled",
            section: "Bağlam",
            label: "Proje primer'ı",
            help: "Alt ajan istemlerine proje özetini ekler.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(true),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_NEOVIM_TG,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "skills_repo",
            section: "Skills",
            label: "Depo skill'leri",
            help: "Çalışma dizinindeki skill'lerin yüklenme kuralı.",
            kind: SettingKind::Enum {
                options: SKILLS_REPO_OPTIONS,
            },
            default: SettingDefault::Str("ask"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NEOVIM_TG,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        // --- Shared non-Neovim keys ---
        SettingDescriptor {
            key: "subagent_default_backend",
            section: "Model",
            label: "Alt ajan varsayılan backend",
            help: "Rol tabanlı alt ajanlar için varsayılan backend.",
            kind: SettingKind::Enum {
                options: BACKEND_OPTIONS.as_slice(),
            },
            default: SettingDefault::Str("agy"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI_TG_ADMIN,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        // --- CLI-editable keys ---
        SettingDescriptor {
            key: "compact_backend",
            section: "Bağlam",
            label: "Sıkıştırma backend",
            help: "/compact özetleyicisi için backend.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "compact_model",
            section: "Bağlam",
            label: "Sıkıştırma modeli",
            help: "/compact özetleyicisi için model.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "compact_reasoning",
            section: "Bağlam",
            label: "Sıkıştırma akıl yürütme",
            help: "/compact özetleyicisi için akıl yürütme seviyesi.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "compact_timeout_secs",
            section: "Bağlam",
            label: "Sıkıştırma zaman aşımı (sn)",
            help: "/compact özetleyicisi için zaman aşımı (10-3600 sn).",
            kind: SettingKind::Int {
                min: 10,
                max: 3600,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_COMPACT_TIMEOUT_SECS),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "advisor_backend",
            section: "Model",
            label: "Danışman backend",
            help: "advisor rolü için varsayılan backend.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "advisor_model",
            section: "Model",
            label: "Danışman modeli",
            help: "advisor rolü için varsayılan model.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "advisor_reasoning",
            section: "Model",
            label: "Danışman akıl yürütme",
            help: "advisor rolü için varsayılan akıl yürütme seviyesi.",
            kind: SettingKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: Some(""),
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_roles",
            section: "Alt ajanlar",
            label: "Alt ajan rol modelleri",
            help: "Rol ve backend bazlı model/akıl yürütme geçersiz kılmaları.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_session_ttl_secs",
            section: "Alt ajanlar",
            label: "Alt ajan oturum TTL (sn)",
            help: "Alt ajan oturum havuzu boşta kalma süresi; 0 kapatır.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_SUBAGENT_SESSION_TTL_SECS),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_stagger",
            section: "Alt ajanlar",
            label: "Alt ajan kademeleme",
            help: "Aynı backend/model/cwd paylaşan arka plan alt ajanlarını kademeler.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(true),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_root_cwd",
            section: "Alt ajanlar",
            label: "Alt ajan kök çalışma dizini",
            help: "Alt ajanları çalışma kökü dizininde açar.",
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_max_timeout_ms",
            section: "Alt ajanlar",
            label: "Alt ajan maks. zaman aşımı (ms)",
            help: "Alt ajan timeout_ms üst sınırı.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_SUBAGENT_MAX_TIMEOUT_MS),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "replay_resume_chars",
            section: "Bağlam",
            label: "Devam replay karakter bütçesi",
            help: "Yerel session/load olmadan devam edilirken kullanılan karakter sınırı.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_REPLAY_RESUME_CHARS as u64),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "replay_subagent_chars",
            section: "Bağlam",
            label: "Alt ajan replay karakter bütçesi",
            help: "Önceki oturumdan devam eden alt ajan için replay karakter sınırı.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_REPLAY_SUBAGENT_CHARS as u64),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "replay_budget_tokens",
            section: "Bağlam",
            label: "Replay token bütçesi",
            help: "Ayarlandığında replay_*_chars yerine yaklaşık token sınırı kullanır.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_idle_ttl_secs",
            section: "Alt ajanlar",
            label: "Sıcak ACP süreç TTL (sn)",
            help: "Boşta sıcak ACP süreç süresi; ayarlanmazsa subagent_session_ttl_secs izlenir.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_max_pool_size",
            section: "Alt ajanlar",
            label: "Maks. sıcak ACP süreç sayısı",
            help: "Havuzda tutulacak en fazla sıcak ACP süreci.",
            kind: SettingKind::Int {
                min: 0,
                max: i64::MAX,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_SUBAGENT_MAX_POOL_SIZE as u64),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_max_sessions_served",
            section: "Alt ajanlar",
            label: "Süreç başı maks. oturum",
            help: "Sıcak süreç bu kadar oturumdan sonra yenilenir.",
            kind: SettingKind::Int {
                min: 0,
                max: u32::MAX as i64,
                step: 1,
            },
            default: SettingDefault::Int(DEFAULT_SUBAGENT_MAX_SESSIONS_SERVED as u64),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "subagent_session_caps",
            section: "Alt ajanlar",
            label: "Süreç başı eşzamanlı oturum limitleri",
            help: "Backend bazlı ACP süreç oturum sınırları.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_CLI,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        // --- Legacy / file-only keys ---
        SettingDescriptor {
            key: "role_candidates",
            section: "Alt ajanlar",
            label: "Rol adayları (eski)",
            help: "Eski alan; role_candidates.json dosyasına taşındı.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NONE,
            human_only: false,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        // --- Operator / file-only keys ---
        SettingDescriptor {
            key: "custom_backends",
            section: "Operatör",
            label: "Özel backend tanımları",
            help: "Yalnızca operatör tarafından settings.json içinde tanımlanır.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NONE,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "trusted_skill_dirs",
            section: "Skills",
            label: "Güvenilen repo skill dizinleri",
            help: "Yalnızca kullanıcı onayıyla yönetilen dizin özetleri.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NONE,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "account_isolation",
            section: "Hesaplar",
            label: "Hesap izolasyon modu",
            help: "Ajan CLI süreçleri için hesap izolasyon modu (dotfiles veya strict).",
            kind: SettingKind::Enum {
                options: ACCOUNT_ISOLATION_OPTIONS,
            },
            default: SettingDefault::Str("dotfiles"),
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NONE,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
        SettingDescriptor {
            key: "cache_robin",
            section: "Hesaplar",
            label: "Ağırlıklı cache_robin ayarları",
            help: "Yalnızca operatör tarafından settings.json içinde ayarlanır.",
            kind: SettingKind::Structured,
            default: SettingDefault::Unset,
            reset: ResetBehavior::RemoveKey,
            editable_surfaces: SURFACES_NONE,
            human_only: true,
            applies: SettingApplies::NextSession,
            unset_sentinel: None,
            ui_step_only: false,
        },
    ]
});

static NEOVIM_UI_SCHEMA: LazyLock<Vec<UiFieldSpec>> = LazyLock::new(|| {
    SETTINGS_DESCRIPTORS
        .iter()
        .filter_map(SettingDescriptor::ui_field_spec)
        .collect()
});

/// Returns all known setting descriptors in canonical order.
pub fn setting_descriptors() -> &'static [SettingDescriptor] {
    SETTINGS_DESCRIPTORS.as_slice()
}

/// Looks up a setting descriptor by its JSON key.
pub fn setting_descriptor(key: &str) -> Option<&'static SettingDescriptor> {
    SETTINGS_DESCRIPTORS.iter().find(|desc| desc.key == key)
}

/// Returns descriptors editable on `surface`, preserving table order.
pub fn descriptors_for_surface(surface: SettingSurface) -> Vec<&'static SettingDescriptor> {
    SETTINGS_DESCRIPTORS
        .iter()
        .filter(|desc| desc.supports(surface))
        .collect()
}

/// Returns the allowlisted Neovim `settings/get` field specs in display order.
pub fn neovim_ui_schema() -> &'static [UiFieldSpec] {
    NEOVIM_UI_SCHEMA.as_slice()
}

/// Looks up one Neovim `UiFieldSpec` by key.
pub fn neovim_field_spec(key: &str) -> Option<&'static UiFieldSpec> {
    neovim_ui_schema().iter().find(|spec| spec.key == key)
}

/// Validates a JSON value against a Neovim `UiFieldSpec`.
/// `Ok(None)` removes the key, restoring the default.
pub fn validate_ui_field_value(
    spec: &UiFieldSpec,
    value: &Value,
) -> std::result::Result<Option<Value>, SettingValidationError> {
    if spec.read_only {
        return Err(SettingValidationError::Denied(format!(
            "`{}` is read-only",
            spec.key
        )));
    }
    if value.is_null() {
        return Ok(None);
    }
    let bad = |what: &str| SettingValidationError::Invalid(format!("`{}` {what}", spec.key));
    match spec.kind {
        SettingKind::Bool => {
            let flag = value
                .as_bool()
                .ok_or_else(|| bad("must be true or false"))?;
            Ok(Some(Value::Bool(flag)))
        }
        SettingKind::Enum { options } => {
            let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
            if !options.contains(&text) {
                return Err(bad(&format!("must be one of {}", options.join(", "))));
            }
            // `auto` is how the UI says "unset".
            Ok((text != "auto").then(|| json!(text)))
        }
        SettingKind::Int { min, max, step } => {
            let number = value.as_i64().ok_or_else(|| bad("must be an integer"))?;
            if number < min || number > max {
                return Err(bad(&format!("must be between {min} and {max}")));
            }
            if step > 0 && (number - min) % step != 0 {
                return Err(bad(&format!("must be a multiple of {step}")));
            }
            Ok(Some(json!(number)))
        }
        SettingKind::Str { max_len } => {
            let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
            if text.len() > max_len {
                return Err(bad(&format!("is longer than {max_len} bytes")));
            }
            if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(bad("must not contain spaces or control characters"));
            }
            Ok((!text.is_empty()).then(|| json!(text)))
        }
        SettingKind::Structured => Err(SettingValidationError::Denied(format!(
            "`{}` is not editable in the UI",
            spec.key
        ))),
    }
}

/// Validates a JSON value for `desc` on `surface`.
/// `Ok(None)` removes the key, restoring the default.
pub fn validate_json_value(
    desc: &SettingDescriptor,
    surface: SettingSurface,
    value: &Value,
) -> std::result::Result<Option<Value>, SettingValidationError> {
    if !desc.supports(surface) {
        return Err(SettingValidationError::Denied(format!(
            "`{}` is not editable on this surface",
            desc.key
        )));
    }
    match surface {
        SettingSurface::Neovim => {
            let spec = desc.ui_field_spec().ok_or_else(|| {
                SettingValidationError::Denied(format!(
                    "`{}` is not editable on this surface",
                    desc.key
                ))
            })?;
            validate_ui_field_value(&spec, value)
        }
        SettingSurface::AdminApi => match desc.key {
            "compact_stale_ttl_secs" => match value {
                Value::Null => Ok(None),
                Value::String(s) if s.trim().eq_ignore_ascii_case("default") => Ok(None),
                Value::Number(n) => match n.as_u64() {
                    Some(secs) => Ok(Some(json!(secs))),
                    None => Err(SettingValidationError::Invalid(
                        "compact_stale_ttl_secs must be a non-negative integer".to_string(),
                    )),
                },
                _ => Err(SettingValidationError::Invalid(
                    "compact_stale_ttl_secs must be null, \"default\" or a non-negative integer"
                        .to_string(),
                )),
            },
            "subagent_default_backend" => match value {
                Value::Null => Ok(None),
                Value::String(s) => {
                    let backend = s.trim().to_ascii_lowercase();
                    if backend == "default" {
                        return Ok(None);
                    }
                    let allowed = settings_ids();
                    if !allowed.contains(&backend.as_str()) {
                        return Err(SettingValidationError::Invalid(format!(
                            "subagent_default_backend must be one of {} | default",
                            allowed.join(" | ")
                        )));
                    }
                    Ok(Some(json!(backend)))
                }
                _ => Err(SettingValidationError::Invalid(
                    "subagent_default_backend must be a string".to_string(),
                )),
            },
            _ => Err(SettingValidationError::Denied(format!(
                "`{}` is not editable on this surface",
                desc.key
            ))),
        },
        SettingSurface::Cli | SettingSurface::Telegram => {
            if value.is_null() {
                return Ok(None);
            }
            let bad =
                |what: &str| SettingValidationError::Invalid(format!("`{}` {what}", desc.key));
            match desc.kind {
                SettingKind::Bool => {
                    let flag = value
                        .as_bool()
                        .ok_or_else(|| bad("must be true or false"))?;
                    Ok(Some(Value::Bool(flag)))
                }
                SettingKind::Enum { options } => {
                    let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
                    if !options.contains(&text) {
                        return Err(bad(&format!("must be one of {}", options.join(", "))));
                    }
                    Ok((desc.unset_sentinel != Some(text)).then(|| json!(text)))
                }
                SettingKind::Int { min, max, step } => {
                    let number = value.as_i64().ok_or_else(|| bad("must be an integer"))?;
                    if number < min || number > max {
                        return Err(bad(&format!("must be between {min} and {max}")));
                    }
                    if step > 0 && !desc.ui_step_only && (number - min) % step != 0 {
                        return Err(bad(&format!("must be a multiple of {step}")));
                    }
                    Ok(Some(json!(number)))
                }
                SettingKind::Str { max_len } => {
                    let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
                    if text.len() > max_len {
                        return Err(bad(&format!("is longer than {max_len} bytes")));
                    }
                    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
                        return Err(bad("must not contain spaces or control characters"));
                    }
                    Ok((desc.unset_sentinel != Some(text)).then(|| json!(text)))
                }
                SettingKind::Structured => Err(SettingValidationError::Denied(format!(
                    "`{}` is not editable on this surface",
                    desc.key
                ))),
            }
        }
    }
}

/// Parses human text input (for Telegram `/settings` and CLI) and validates it on `surface`.
/// Reset tokens (`default`, `reset`, `clear`) return `Ok(None)`.
pub fn parse_text_value(
    desc: &SettingDescriptor,
    surface: SettingSurface,
    raw: &str,
) -> std::result::Result<Option<Value>, SettingValidationError> {
    if !desc.supports(surface) {
        return Err(SettingValidationError::Denied(format!(
            "`{}` is not editable on this surface",
            desc.key
        )));
    }
    if SettingDescriptor::is_reset_token(raw) {
        return Ok(None);
    }
    match desc.kind {
        SettingKind::Bool => {
            let flag = match raw.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => true,
                "off" | "false" | "no" | "0" => false,
                _ => {
                    return Err(SettingValidationError::Invalid(format!(
                        "`{}` must be on/off (or true/false)",
                        desc.key
                    )));
                }
            };
            validate_json_value(desc, surface, &Value::Bool(flag))
        }
        SettingKind::Enum { .. } => {
            let norm = raw.trim().to_ascii_lowercase();
            validate_json_value(desc, surface, &Value::String(norm))
        }
        SettingKind::Int { .. } => {
            let number: i64 = raw.trim().parse().map_err(|_| {
                SettingValidationError::Invalid(format!("`{}` must be an integer", desc.key))
            })?;
            validate_json_value(desc, surface, &json!(number))
        }
        SettingKind::Str { .. } => {
            let trimmed = raw.trim();
            validate_json_value(desc, surface, &Value::String(trimmed.to_string()))
        }
        SettingKind::Structured => Err(SettingValidationError::Denied(format!(
            "`{}` is not editable on this surface",
            desc.key
        ))),
    }
}

/// Returns the effective JSON value for display on user-facing surfaces, redacting strings.
/// Operator-only and structured keys return `None`.
pub fn effective_json_value(
    desc: &SettingDescriptor,
    settings: &HarnessSettings,
    show_thoughts: bool,
) -> Option<Value> {
    let text =
        |v: &Option<String>, unset: &str| json!(redact_secrets(v.as_deref().unwrap_or(unset)));
    let opt_text = |v: &Option<String>| {
        v.as_deref()
            .map(|s| json!(redact_secrets(s)))
            .unwrap_or(Value::Null)
    };
    Some(match desc.key {
        "default_backend" => text(&settings.default_backend, "auto"),
        "default_model" => text(&settings.default_model, ""),
        "default_reasoning" => text(&settings.default_reasoning, "auto"),
        "account_strategy" => json!(settings.account_strategy),
        "show_thoughts" => json!(show_thoughts),
        "rtk_condense" => json!(settings.rtk_condense),
        "native_compact" => json!(settings.native_compact),
        "compact_stale_ttl_secs" => json!(settings.compact_stale_ttl_secs()),
        "backend_switch_replay" => json!(settings.backend_switch_replay_enabled()),
        "primer_enabled" => json!(settings.primer_enabled()),
        "skills_repo" => json!(settings.skills_repo),
        "subagent_default_backend" => opt_text(&settings.subagent_default_backend),
        "compact_backend" => opt_text(&settings.compact_backend),
        "compact_model" => opt_text(&settings.compact_model),
        "compact_reasoning" => opt_text(&settings.compact_reasoning),
        "compact_timeout_secs" => json!(super::compact_timeout(settings).as_secs()),
        "advisor_backend" => opt_text(&settings.advisor_backend),
        "advisor_model" => opt_text(&settings.advisor_model),
        "advisor_reasoning" => opt_text(&settings.advisor_reasoning),
        "subagent_session_ttl_secs" => json!(settings.session_ttl_secs()),
        "subagent_stagger" => json!(settings.stagger_enabled()),
        "subagent_root_cwd" => json!(settings.root_cwd_enabled()),
        "subagent_max_timeout_ms" => json!(settings.max_timeout_ms()),
        "replay_resume_chars" => json!(settings.replay_resume_chars()),
        "replay_subagent_chars" => json!(settings.replay_subagent_chars()),
        "replay_budget_tokens" => settings
            .replay_budget_tokens
            .map(|n| json!(n))
            .unwrap_or(Value::Null),
        "subagent_idle_ttl_secs" => json!(settings.idle_ttl_secs()),
        "subagent_max_pool_size" => json!(settings.max_pool_size()),
        "subagent_max_sessions_served" => json!(settings.max_sessions_served()),
        // Structured and operator-only keys are never serialized through this view helper.
        _ => return None,
    })
}

/// Atomically patches one key in `path`, preserving unknown/other keys and validating via
/// `HarnessSettings` deserialization. Corrupt or non-object JSON files are rejected untouched.
pub fn patch_json_setting_in_file(
    path: &Path,
    desc: &SettingDescriptor,
    surface: SettingSurface,
    patch: Option<Value>,
) -> Result<HarnessSettings> {
    if !desc.supports(surface) {
        anyhow::bail!("`{}` is not editable on this surface", desc.key);
    }
    let validated = match patch {
        Some(value) => validate_json_value(desc, surface, &value).map_err(anyhow::Error::new)?,
        None => None,
    };

    let mut map = match std::fs::read_to_string(path) {
        Ok(existing) => {
            if existing.trim().is_empty() {
                serde_json::Map::new()
            } else {
                match serde_json::from_str::<Value>(&existing)
                    .context("existing settings.json is not valid JSON")?
                {
                    Value::Object(map) => map,
                    _ => anyhow::bail!("existing settings.json is not a JSON object"),
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read settings file {}", path.display()));
        }
    };

    match validated {
        Some(value) => {
            map.insert(desc.key.to_string(), value);
        }
        None => {
            map.remove(desc.key);
        }
    }

    let settings: HarnessSettings = serde_json::from_value(Value::Object(map.clone()))
        .context("settings.json has a value of the wrong type")?;
    let mut json = serde_json::to_string_pretty(&Value::Object(map))
        .context("failed to serialize harness settings")?;
    json.push('\n');
    write_atomic_owner_only(path, json.as_bytes())?;
    Ok(settings)
}

/// Temporary file, fsync, atomic rename; always `0o600` on Unix (does not inherit looser modes).
fn write_atomic_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = (|| -> Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "failed to replace {} with {}",
                path.display(),
                tmp_path.display()
            )
        })
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    written
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::accounts::{AccountStrategy, CacheRobinSettings};
    use crate::settings::{AccountIsolationMode, CustomBackendSpec, RepoSkillsMode, RoleModel};

    #[test]
    fn every_harness_settings_field_has_a_unique_descriptor() {
        let mut subagent_roles = BTreeMap::new();
        let mut role_map = BTreeMap::new();
        role_map.insert(
            "claude".to_string(),
            RoleModel {
                model: "sonnet".to_string(),
                reasoning: Some("high".to_string()),
            },
        );
        subagent_roles.insert("coder".to_string(), role_map);

        let mut role_candidates = BTreeMap::new();
        role_candidates.insert("coder".to_string(), vec!["claude/sonnet-high".to_string()]);

        let mut subagent_session_caps = BTreeMap::new();
        subagent_session_caps.insert("claude".to_string(), 4);

        let mut custom_backends = BTreeMap::new();
        custom_backends.insert(
            "my_backend".to_string(),
            CustomBackendSpec {
                cmd: "my-acp".to_string(),
                args: vec!["--stdio".to_string()],
            },
        );

        let mut trusted_skill_dirs = BTreeMap::new();
        trusted_skill_dirs.insert("/tmp/repo".to_string(), "deadbeef".to_string());

        let settings = HarnessSettings {
            compact_backend: Some("claude".to_string()),
            compact_model: Some("haiku".to_string()),
            compact_reasoning: Some("low".to_string()),
            compact_timeout_secs: Some(90),
            compact_stale_ttl_secs: Some(3600),
            native_compact: true,
            default_backend: Some("claude".to_string()),
            default_model: Some("sonnet".to_string()),
            default_reasoning: Some("high".to_string()),
            advisor_backend: Some("claude".to_string()),
            advisor_model: Some("opus".to_string()),
            advisor_reasoning: Some("high".to_string()),
            subagent_default_backend: Some("agy".to_string()),
            subagent_roles,
            role_candidates,
            subagent_session_ttl_secs: Some(600),
            subagent_stagger: Some(false),
            subagent_root_cwd: Some(true),
            subagent_max_timeout_ms: Some(900_000),
            backend_switch_replay: Some(false),
            replay_resume_chars: Some(4096),
            replay_subagent_chars: Some(4096),
            replay_budget_tokens: Some(1024),
            subagent_idle_ttl_secs: Some(120),
            subagent_max_pool_size: Some(4),
            subagent_max_sessions_served: Some(16),
            subagent_session_caps,
            primer_enabled: Some(false),
            rtk_condense: true,
            custom_backends,
            skills_repo: RepoSkillsMode::On,
            trusted_skill_dirs,
            account_strategy: AccountStrategy::RoundRobin,
            account_isolation: AccountIsolationMode::Strict,
            cache_robin: CacheRobinSettings {
                weighted: false,
                ..CacheRobinSettings::default()
            },
        };

        let serialized = serde_json::to_value(&settings).expect("serialize HarnessSettings");
        let map = serialized.as_object().expect("JSON object");
        assert_eq!(map.len(), 35, "expected all 35 HarnessSettings fields");

        let mut seen = BTreeSet::new();
        for desc in setting_descriptors() {
            assert!(seen.insert(desc.key), "duplicate descriptor `{}`", desc.key);
        }
        assert_eq!(seen.len(), 36, "expected 35 struct fields + show_thoughts");

        for key in map.keys() {
            assert!(
                seen.contains(key.as_str()),
                "missing descriptor for HarnessSettings field `{key}`"
            );
        }
        let extras: Vec<&str> = seen
            .iter()
            .copied()
            .filter(|k| !map.contains_key(*k))
            .collect();
        assert_eq!(extras, ["show_thoughts"]);
    }

    #[test]
    fn surface_inventories_and_defaults_are_frozen() {
        let neovim_keys: Vec<&str> = descriptors_for_surface(SettingSurface::Neovim)
            .into_iter()
            .map(|d| d.key)
            .collect();
        assert_eq!(
            neovim_keys,
            [
                "default_backend",
                "default_model",
                "default_reasoning",
                "account_strategy",
                "show_thoughts",
                "rtk_condense",
                "native_compact",
                "compact_stale_ttl_secs",
                "backend_switch_replay",
                "primer_enabled",
                "skills_repo",
            ]
        );
        let ui_keys: Vec<&str> = neovim_ui_schema().iter().map(|s| s.key).collect();
        assert_eq!(ui_keys, neovim_keys);

        let admin_keys: Vec<&str> = descriptors_for_surface(SettingSurface::AdminApi)
            .into_iter()
            .map(|d| d.key)
            .collect();
        assert_eq!(
            admin_keys,
            ["compact_stale_ttl_secs", "subagent_default_backend"]
        );

        let telegram_keys: Vec<&str> = descriptors_for_surface(SettingSurface::Telegram)
            .into_iter()
            .map(|d| d.key)
            .collect();
        assert_eq!(
            telegram_keys,
            [
                "default_backend",
                "default_model",
                "default_reasoning",
                "account_strategy",
                "rtk_condense",
                "native_compact",
                "compact_stale_ttl_secs",
                "backend_switch_replay",
                "primer_enabled",
                "skills_repo",
                "subagent_default_backend",
            ]
        );

        for op_key in [
            "custom_backends",
            "trusted_skill_dirs",
            "account_isolation",
            "cache_robin",
        ] {
            let desc = setting_descriptor(op_key).expect("operator key descriptor");
            assert!(desc.human_only, "{op_key} must be human_only");
            assert!(
                desc.editable_surfaces.is_empty(),
                "{op_key} must have no editable surfaces"
            );
            assert!(desc.ui_field_spec().is_none());
            assert!(effective_json_value(desc, &HarnessSettings::default(), false).is_none());
        }

        let strategy = setting_descriptor("account_strategy").expect("account_strategy");
        assert!(strategy.human_only);
        assert_eq!(strategy.default, SettingDefault::Str("cache_robin"));

        let skills = setting_descriptor("skills_repo").expect("skills_repo");
        assert!(skills.human_only);
        assert_eq!(skills.default, SettingDefault::Str("ask"));

        let ttl = setting_descriptor("compact_stale_ttl_secs").expect("compact_stale_ttl_secs");
        assert_eq!(ttl.default, SettingDefault::Int(172_800));
        assert!(ttl.ui_step_only);

        let expected_backends = settings_ids();
        let expected_levels = settings_levels();
        for key in ["default_backend", "subagent_default_backend"] {
            let desc = setting_descriptor(key).expect(key);
            match desc.kind {
                SettingKind::Enum { options } => {
                    assert_eq!(options, expected_backends.as_slice(), "{key}");
                }
                other => panic!("expected Enum for {key}, got {other:?}"),
            }
        }
        match setting_descriptor("default_reasoning")
            .expect("default_reasoning")
            .kind
        {
            SettingKind::Enum { options } => {
                assert_eq!(options, expected_levels.as_slice());
            }
            other => panic!("expected Enum for default_reasoning, got {other:?}"),
        }
    }

    #[test]
    fn neovim_ui_schema_contains_no_forbidden_terms() {
        let schema = neovim_ui_schema();
        assert_eq!(schema.len(), 11);

        let value = serde_json::to_value(schema).expect("serialize neovim ui schema");
        let arr = value.as_array().expect("schema array");
        let expected_fields: BTreeSet<&str> = [
            "key",
            "section",
            "label",
            "help",
            "kind",
            "default",
            "applies",
            "read_only",
        ]
        .into_iter()
        .collect();
        for item in arr {
            let obj = item.as_object().expect("field object");
            let actual_fields: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            assert_eq!(
                actual_fields, expected_fields,
                "unexpected wire fields: {obj:?}"
            );
        }

        let schema_text = serde_json::to_string(&value)
            .expect("serialize schema text")
            .to_ascii_lowercase();
        for forbidden in [
            "cmd",
            "command",
            "args",
            "env",
            "custom_backends",
            "resolve_command",
            "token",
            "secret",
            "credential",
            "accesstoken",
            "api_key",
            "apikey",
            "password",
            "oauth",
            "auth",
            "trusted_skill_dirs",
            "accounts",
        ] {
            assert!(
                !schema_text.contains(forbidden),
                "unexpected `{forbidden}` in neovim schema: {schema_text}"
            );
        }
    }

    #[test]
    fn validation_and_reset_semantics_per_surface() {
        let backend = setting_descriptor("default_backend").expect("default_backend");
        let model = setting_descriptor("default_model").expect("default_model");
        let strategy = setting_descriptor("account_strategy").expect("account_strategy");
        let ttl = setting_descriptor("compact_stale_ttl_secs").expect("compact_stale_ttl_secs");
        let compact = setting_descriptor("native_compact").expect("native_compact");
        let sub_backend =
            setting_descriptor("subagent_default_backend").expect("subagent_default_backend");
        let custom = setting_descriptor("custom_backends").expect("custom_backends");

        // Neovim validation
        assert_eq!(
            validate_json_value(compact, SettingSurface::Neovim, &json!(true)),
            Ok(Some(json!(true)))
        );
        assert_eq!(
            validate_json_value(compact, SettingSurface::Neovim, &json!(null)),
            Ok(None)
        );
        assert!(matches!(
            validate_json_value(compact, SettingSurface::Neovim, &json!("yes")),
            Err(SettingValidationError::Invalid(_))
        ));
        assert_eq!(
            validate_json_value(backend, SettingSurface::Neovim, &json!("auto")),
            Ok(None)
        );
        assert_eq!(
            validate_json_value(backend, SettingSurface::Neovim, &json!("claude")),
            Ok(Some(json!("claude")))
        );
        assert_eq!(
            validate_json_value(model, SettingSurface::Neovim, &json!("")),
            Ok(None)
        );
        assert!(matches!(
            validate_json_value(model, SettingSurface::Neovim, &json!("two words")),
            Err(SettingValidationError::Invalid(_))
        ));
        assert!(matches!(
            validate_json_value(model, SettingSurface::Neovim, &json!("a\nb")),
            Err(SettingValidationError::Invalid(_))
        ));
        assert!(matches!(
            validate_json_value(model, SettingSurface::Neovim, &json!("m".repeat(129))),
            Err(SettingValidationError::Invalid(_))
        ));
        assert!(matches!(
            validate_json_value(strategy, SettingSurface::Neovim, &json!("sticky_robin")),
            Err(SettingValidationError::Invalid(_))
        ));
        assert_eq!(
            validate_json_value(ttl, SettingSurface::Neovim, &json!(600)),
            Ok(Some(json!(600)))
        );
        for bad in [json!(-300), json!(605_100), json!(601), json!("600")] {
            assert!(
                matches!(
                    validate_json_value(ttl, SettingSurface::Neovim, &bad),
                    Err(SettingValidationError::Invalid(_))
                ),
                "expected invalid for {bad}"
            );
        }

        let mut ro_spec = compact.ui_field_spec().expect("ui spec");
        ro_spec.read_only = true;
        assert_eq!(
            validate_ui_field_value(&ro_spec, &json!(true)),
            Err(SettingValidationError::Denied(
                "`native_compact` is read-only".to_string()
            ))
        );

        // AdminApi validation
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!(5)),
            Ok(Some(json!(5)))
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!(0)),
            Ok(Some(json!(0)))
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!(null)),
            Ok(None)
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!("default")),
            Ok(None)
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!(-1)),
            Err(SettingValidationError::Invalid(
                "compact_stale_ttl_secs must be a non-negative integer".to_string()
            ))
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!(1.5)),
            Err(SettingValidationError::Invalid(
                "compact_stale_ttl_secs must be a non-negative integer".to_string()
            ))
        );
        assert_eq!(
            validate_json_value(ttl, SettingSurface::AdminApi, &json!("soon")),
            Err(SettingValidationError::Invalid(
                "compact_stale_ttl_secs must be null, \"default\" or a non-negative integer"
                    .to_string()
            ))
        );

        assert_eq!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!("CLAUDE")),
            Ok(Some(json!("claude")))
        );
        assert_eq!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!("auto")),
            Ok(Some(json!("auto")))
        );
        assert_eq!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!("default")),
            Ok(None)
        );
        assert_eq!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!(null)),
            Ok(None)
        );
        assert!(matches!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!("gemini")),
            Err(SettingValidationError::Invalid(_))
        ));
        assert_eq!(
            validate_json_value(sub_backend, SettingSurface::AdminApi, &json!(42)),
            Err(SettingValidationError::Invalid(
                "subagent_default_backend must be a string".to_string()
            ))
        );
        assert!(matches!(
            validate_json_value(compact, SettingSurface::AdminApi, &json!(true)),
            Err(SettingValidationError::Denied(_))
        ));

        // Telegram text parsing
        assert_eq!(
            parse_text_value(compact, SettingSurface::Telegram, "ON"),
            Ok(Some(json!(true)))
        );
        assert_eq!(
            parse_text_value(compact, SettingSurface::Telegram, "off"),
            Ok(Some(json!(false)))
        );
        assert_eq!(
            parse_text_value(compact, SettingSurface::Telegram, "reset"),
            Ok(None)
        );
        assert_eq!(
            parse_text_value(backend, SettingSurface::Telegram, "CLAUDE"),
            Ok(Some(json!("claude")))
        );
        assert_eq!(
            parse_text_value(backend, SettingSurface::Telegram, "auto"),
            Ok(None)
        );
        assert_eq!(
            parse_text_value(sub_backend, SettingSurface::Telegram, "auto"),
            Ok(Some(json!("auto")))
        );
        assert_eq!(
            parse_text_value(ttl, SettingSurface::Telegram, "45"),
            Ok(Some(json!(45)))
        );
        assert_eq!(
            parse_text_value(ttl, SettingSurface::Telegram, "clear"),
            Ok(None)
        );
        assert_eq!(
            parse_text_value(model, SettingSurface::Telegram, "claude-sonnet-4"),
            Ok(Some(json!("claude-sonnet-4")))
        );
        assert_eq!(
            parse_text_value(model, SettingSurface::Telegram, "default"),
            Ok(None)
        );
        assert!(matches!(
            parse_text_value(custom, SettingSurface::Telegram, "{}"),
            Err(SettingValidationError::Denied(_))
        ));
    }

    #[test]
    fn patch_json_setting_in_file_preserves_unknown_keys_and_rejects_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"design":{"panels":{}},"future_key":[1,2],"default_reasoning":"low"}"#,
        )
        .expect("seed settings");

        let backend = setting_descriptor("default_backend").expect("default_backend");
        let reasoning = setting_descriptor("default_reasoning").expect("default_reasoning");

        let updated = patch_json_setting_in_file(
            &path,
            backend,
            SettingSurface::Neovim,
            Some(json!("claude")),
        )
        .expect("patch default_backend");
        assert_eq!(updated.default_backend.as_deref(), Some("claude"));
        assert_eq!(updated.default_reasoning.as_deref(), Some("low"));

        let reset = patch_json_setting_in_file(&path, reasoning, SettingSurface::Neovim, None)
            .expect("reset default_reasoning");
        assert_eq!(reset.default_reasoning, None);

        let saved: Value = serde_json::from_slice(&std::fs::read(&path).expect("read saved"))
            .expect("parse saved");
        assert_eq!(saved["design"], json!({"panels": {}}));
        assert_eq!(saved["future_key"], json!([1, 2]));
        assert_eq!(saved["default_backend"], json!("claude"));
        assert!(saved.get("default_reasoning").is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let corrupt = b"{not valid json";
        std::fs::write(&path, corrupt).expect("write corrupt");
        assert!(
            patch_json_setting_in_file(&path, backend, SettingSurface::Neovim, Some(json!("agy")),)
                .is_err()
        );
        assert_eq!(std::fs::read(&path).expect("read corrupt"), corrupt);

        let non_object = b"[1, 2, 3]";
        std::fs::write(&path, non_object).expect("write array");
        assert!(
            patch_json_setting_in_file(&path, backend, SettingSurface::Neovim, Some(json!("agy")),)
                .is_err()
        );
        assert_eq!(std::fs::read(&path).expect("read array"), non_object);
    }
}
