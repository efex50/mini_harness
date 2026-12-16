//! Schema-driven `settings/get` and `settings/update` for the Neovim settings editor.
//!
//! Only the keys in [`SETTINGS_SCHEMA`] are ever read into a view or written. Updates patch the
//! raw JSON object, so keys this module does not know about survive. These methods are
//! reachable only through the Lua JSON-RPC channel, never from agent or model output.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::sync::LazyLock;

use super::*;
use crate::backends::selection::{settings_ids, settings_levels};
use crate::history::DEFAULT_COMPACT_STALE_TTL_SECS;
use serde::Serialize;
use serde_json::Map;

const REV_MISSING: &str = "none";
const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_MODEL_LEN: usize = 128;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum FieldKind {
    Bool,
    Enum { options: &'static [&'static str] },
    Int { min: i64, max: i64, step: i64 },
    Str { max_len: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Applies {
    Live,
    NextSession,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(untagged)]
pub(super) enum DefaultValue {
    Bool(bool),
    Int(u64),
    Str(&'static str),
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(super) struct FieldSpec {
    pub(super) key: &'static str,
    pub(super) section: &'static str,
    pub(super) label: &'static str,
    pub(super) help: &'static str,
    pub(super) kind: FieldKind,
    pub(super) default: DefaultValue,
    pub(super) applies: Applies,
    pub(super) read_only: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct SettingsView {
    pub(super) rev: String,
    pub(super) values: Map<String, Value>,
    pub(super) schema: &'static [FieldSpec],
}

const fn field(
    key: &'static str,
    section: &'static str,
    label: &'static str,
    help: &'static str,
    kind: FieldKind,
    default: DefaultValue,
    applies: Applies,
) -> FieldSpec {
    FieldSpec {
        key,
        section,
        label,
        help,
        kind,
        default,
        applies,
        read_only: false,
    }
}

static BACKEND_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(settings_ids);
static REASONING_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(settings_levels);

/// The only settings the UI can see or change.
pub(super) static SETTINGS_SCHEMA: LazyLock<Vec<FieldSpec>> = LazyLock::new(|| {
    vec![
        field(
            "default_backend",
            "Model",
            "Varsayılan backend",
            "Yeni oturumlarda kullanılacak backend.",
            FieldKind::Enum {
                options: BACKEND_OPTIONS.as_slice(),
            },
            DefaultValue::Str("auto"),
            Applies::NextSession,
        ),
        field(
            "default_model",
            "Model",
            "Varsayılan model",
            "Boş bırakılırsa backend varsayılanı kullanılır.",
            FieldKind::Str {
                max_len: MAX_MODEL_LEN,
            },
            DefaultValue::Str(""),
            Applies::NextSession,
        ),
        field(
            "default_reasoning",
            "Model",
            "Varsayılan akıl yürütme",
            "Akıl yürütme seviyesi.",
            FieldKind::Enum {
                options: REASONING_OPTIONS.as_slice(),
            },
            DefaultValue::Str("auto"),
            Applies::NextSession,
        ),
        field(
            "account_strategy",
            "Hesaplar",
            "Hesap seçme stratejisi",
            "Birden çok hesap varken hangisinin seçileceği.",
            FieldKind::Enum {
                options: crate::settings::ACCOUNT_STRATEGIES,
            },
            DefaultValue::Str("failover"),
            Applies::NextSession,
        ),
        field(
            "show_thoughts",
            "Görünüm",
            "Düşünceleri göster",
            "Ajanın düşünce akışını transkriptte gösterir.",
            FieldKind::Bool,
            DefaultValue::Bool(false),
            Applies::Live,
        ),
        field(
            "rtk_condense",
            "Görünüm",
            "Komut çıktısını sıkıştır (rtk)",
            "Basit shell komutlarının çıktısını rtk ile kısaltır.",
            FieldKind::Bool,
            DefaultValue::Bool(false),
            Applies::Live,
        ),
        field(
            "native_compact",
            "Bağlam",
            "Yerel /compact",
            "Destekleyen backend'lerde ajanın kendi /compact komutunu kullanır.",
            FieldKind::Bool,
            DefaultValue::Bool(false),
            Applies::Live,
        ),
        field(
            "compact_stale_ttl_secs",
            "Bağlam",
            "Eski oturum süresi (sn)",
            "Bu kadar boşta kalan oturum eski sayılır; 0 kapatır.",
            FieldKind::Int {
                min: 0,
                max: 604_800,
                step: 300,
            },
            DefaultValue::Int(DEFAULT_COMPACT_STALE_TTL_SECS),
            Applies::NextSession,
        ),
        field(
            "backend_switch_replay",
            "Bağlam",
            "Backend değişiminde geçmişi aktar",
            "Backend değişince önceki konuşmayı yeni oturuma aktarır.",
            FieldKind::Bool,
            DefaultValue::Bool(true),
            Applies::NextSession,
        ),
        field(
            "primer_enabled",
            "Bağlam",
            "Proje primer'ı",
            "Alt ajan istemlerine proje özetini ekler.",
            FieldKind::Bool,
            DefaultValue::Bool(true),
            Applies::NextSession,
        ),
        field(
            "skills_repo",
            "Skills",
            "Depo skill'leri",
            "Çalışma dizinindeki skill'lerin yüklenme kuralı.",
            FieldKind::Enum {
                options: &["ask", "on", "off"],
            },
            DefaultValue::Str("ask"),
            Applies::NextSession,
        ),
    ]
});

pub(super) fn field_spec(key: &str) -> Option<&'static FieldSpec> {
    SETTINGS_SCHEMA.iter().find(|f| f.key == key)
}

/// Validates `value` for `spec`. `Ok(None)` removes the key, restoring the default.
pub(super) fn check_value(spec: &FieldSpec, value: &Value) -> Result<Option<Value>, RpcError> {
    if spec.read_only {
        return Err((ERR_DENIED, format!("`{}` is read-only", spec.key)));
    }
    if value.is_null() {
        return Ok(None);
    }
    let bad = |what: &str| invalid_params(format!("`{}` {what}", spec.key));
    match spec.kind {
        FieldKind::Bool => {
            let flag = value
                .as_bool()
                .ok_or_else(|| bad("must be true or false"))?;
            Ok(Some(Value::Bool(flag)))
        }
        FieldKind::Enum { options } => {
            let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
            if !options.contains(&text) {
                return Err(bad(&format!("must be one of {}", options.join(", "))));
            }
            // `auto` is how the UI says "unset".
            Ok((text != "auto").then(|| json!(text)))
        }
        FieldKind::Int { min, max, step } => {
            let number = value.as_i64().ok_or_else(|| bad("must be an integer"))?;
            if number < min || number > max {
                return Err(bad(&format!("must be between {min} and {max}")));
            }
            if step > 0 && (number - min) % step != 0 {
                return Err(bad(&format!("must be a multiple of {step}")));
            }
            Ok(Some(json!(number)))
        }
        FieldKind::Str { max_len } => {
            let text = value.as_str().ok_or_else(|| bad("must be a string"))?;
            if text.len() > max_len {
                return Err(bad(&format!("is longer than {max_len} bytes")));
            }
            if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(bad("must not contain spaces or control characters"));
            }
            Ok((!text.is_empty()).then(|| json!(text)))
        }
    }
}

/// Reads the raw settings object and its revision. Errors never name the path.
fn read_raw(path: &Path) -> Result<(String, Map<String, Value>), RpcError> {
    let unreadable = || (ERR_DENIED, "cannot read settings.json".to_string());
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((REV_MISSING.to_string(), Map::new()));
        }
        Err(_) => return Err(unreadable()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err((ERR_DENIED, "settings.json is too large".into()));
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok((sha256_hex(&bytes), map)),
        _ => Err((
            ERR_DENIED,
            "settings.json is not a JSON object; fix it by hand".into(),
        )),
    }
}

fn typed(map: &Map<String, Value>) -> Result<HarnessSettings, RpcError> {
    serde_json::from_value(Value::Object(map.clone())).map_err(|_| {
        (
            ERR_DENIED,
            "settings.json has a value of the wrong type; fix it by hand".into(),
        )
    })
}

/// Builds the view field by field, so a new settings field never leaks by default.
fn view_values(settings: &HarnessSettings, show_thoughts: bool) -> Map<String, Value> {
    let text =
        |v: &Option<String>, unset: &str| json!(redact_secrets(v.as_deref().unwrap_or(unset)));
    let mut values = Map::new();
    for spec in SETTINGS_SCHEMA.iter() {
        let value = match spec.key {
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
            _ => continue,
        };
        values.insert(spec.key.to_string(), value);
    }
    values
}

fn raw_thoughts(map: &Map<String, Value>) -> Option<bool> {
    map.get("show_thoughts").and_then(Value::as_bool)
}

/// Temporary file, fsync, rename; owner-only on Unix.
fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".settings-tmp-{}", random_hex_secure(8)?));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

fn view_json(view: &SettingsView) -> Result<Value, RpcError> {
    serde_json::to_value(view).map_err(|_| (ERR_DENIED, "cannot encode settings".into()))
}

impl UiActor {
    pub(super) fn settings_get(&self) -> Result<Value, RpcError> {
        let (rev, map) = read_raw(&self.settings_path())?;
        let settings = typed(&map)?;
        view_json(&SettingsView {
            rev,
            values: view_values(&settings, raw_thoughts(&map).unwrap_or(false)),
            schema: SETTINGS_SCHEMA.as_slice(),
        })
    }

    pub(super) fn settings_update(&mut self, params: &Value) -> Result<Value, RpcError> {
        let key = req_str(params, "key")?;
        let spec = field_spec(key).ok_or_else(|| invalid_params("unknown setting"))?;
        let value = params
            .get("value")
            .ok_or_else(|| invalid_params("missing `value`"))?;
        let patch = check_value(spec, value)?;
        let rev = req_str(params, "rev")?;

        let path = self.settings_path();
        let (current_rev, mut map) = read_raw(&path)?;
        if rev != current_rev {
            return Err((
                ERR_STALE_REV,
                "stale: settings.json changed on disk; reload and retry".into(),
            ));
        }
        match patch {
            Some(value) => map.insert(spec.key.to_string(), value),
            None => map.remove(spec.key),
        };
        let settings = typed(&map)?;
        let mut json = serde_json::to_string_pretty(&map)
            .map_err(|_| (ERR_DENIED, "cannot encode settings".to_string()))?;
        json.push('\n');
        write_atomic(&path, json.as_bytes()).map_err(|err| {
            tracing::warn!(target: "mh::bridge", "settings not saved: {err:#}");
            (ERR_DENIED, "cannot save settings.json".to_string())
        })?;

        let thoughts = raw_thoughts(&map);
        let view = SettingsView {
            rev: sha256_hex(json.as_bytes()),
            values: view_values(&settings, thoughts.unwrap_or(false)),
            schema: SETTINGS_SCHEMA.as_slice(),
        };
        self.cache_settings(spec, settings, thoughts);
        view_json(&view)
    }

    /// Refreshes the bridge's copy of the settings after a write.
    fn cache_settings(
        &mut self,
        spec: &FieldSpec,
        settings: HarnessSettings,
        show_thoughts: Option<bool>,
    ) {
        if spec.key == "rtk_condense" {
            crate::tools::shell::set_rtk_enabled(settings.rtk_condense);
        }
        self.state.settings = format_settings_lines(&settings, show_thoughts);
        self.state.settings_data = settings;
        self.state.settings_thoughts = show_thoughts;
        if spec.key == "show_thoughts" {
            let thoughts = show_thoughts.unwrap_or(false);
            for tab in self.state.tabs.values_mut() {
                tab.show_thoughts = thoughts;
            }
            if let Some(session) = self.cfg.session.as_mut() {
                session.config.show_thoughts = thoughts;
            }
        }
        self.state.dirty(Panel::Settings);
        if spec.applies == Applies::Live {
            let ids: Vec<String> = self.state.tabs.keys().cloned().collect();
            for id in &ids {
                self.emit_tab_status(id);
            }
        }
    }
}
