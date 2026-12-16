//! Schema-driven `settings/get` and `settings/update` for the Neovim settings editor.
//!
//! Only the keys in [`neovim_ui_schema`] are ever read into a view or written. Updates patch the
//! raw JSON object, so keys this module does not know about survive. These methods are
//! reachable only through the Lua JSON-RPC channel, never from agent or model output.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use super::*;
use crate::settings::{
    SettingApplies as Applies, SettingValidationError, UiFieldSpec as FieldSpec,
    effective_json_value, neovim_field_spec, neovim_ui_schema, setting_descriptor,
    validate_ui_field_value,
};
use serde::Serialize;
use serde_json::Map;

const REV_MISSING: &str = "none";
const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub(super) struct SettingsView {
    pub(super) rev: String,
    pub(super) values: Map<String, Value>,
    pub(super) schema: &'static [FieldSpec],
}

pub(super) fn field_spec(key: &str) -> Option<&'static FieldSpec> {
    neovim_field_spec(key)
}

/// Validates `value` for `spec`. `Ok(None)` removes the key, restoring the default.
pub(super) fn check_value(spec: &FieldSpec, value: &Value) -> Result<Option<Value>, RpcError> {
    validate_ui_field_value(spec, value).map_err(|err| match err {
        SettingValidationError::Denied(msg) => (ERR_DENIED, msg),
        SettingValidationError::Invalid(msg) => invalid_params(msg),
    })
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
    let mut values = Map::new();
    for spec in neovim_ui_schema() {
        if let Some(value) = setting_descriptor(spec.key)
            .and_then(|desc| effective_json_value(desc, settings, show_thoughts))
        {
            values.insert(spec.key.to_string(), value);
        }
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
            schema: neovim_ui_schema(),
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
            schema: neovim_ui_schema(),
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
