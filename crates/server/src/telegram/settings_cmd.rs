//! `/settings` Telegram Admin DM command for viewing and updating `HarnessSettings`.
//!
//! Security:
//! - Restricted to **private Admin DMs** (`chat_id > 0 && chat_id == user_id && level >= Admin`).
//! - Mutations go through a 60-second `[Confirm] [Abort]` step-up confirmation card before
//!   writing `settings.json`, and the authorization check is re-verified on confirmation.
//! - Keys, labels, help text, defaults, options, validation, reset semantics, and applicability
//!   are derived exclusively from `harness_agent::settings` (`SettingSurface::Telegram`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_agent::settings::{
    HarnessSettings, SettingApplies, SettingDefault, SettingDescriptor, SettingKind,
    SettingSurface, descriptors_for_surface, effective_json_value, load_settings_from,
    parse_text_value, patch_json_setting_in_file, setting_descriptor,
};
use harness_core::fleet::redact::redact_secrets;
use serde_json::{Value, json};

use crate::fleet::server::FleetState;
use crate::fleet::tokens::AdminLevel;
use crate::telegram::TelegramHub;
use crate::telegram::auth::TgPrincipal;
use crate::telegram::dispatch::post_step_up_confirm;
use crate::telegram::interact::PendingAction;
use crate::telegram::render::escape_html;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedSettingsCmd {
    ListAll,
    ShowKey(&'static str),
    Mutate {
        key: &'static str,
        value_json: Option<String>,
        summary: String,
    },
}

fn is_private_admin_dm(principal: &TgPrincipal) -> bool {
    principal.level >= AdminLevel::Admin
        && principal.chat_id > 0
        && principal.chat_id == principal.user_id
}

/// Resolves the `settings.json` path used by Telegram `/settings`.
///
/// In unit tests this always points to a sibling file next to `fleet.cfg.token_store_path`
/// (or `None` for memory-only fleets) so tests never touch the host `~/.config/mini_harness`.
fn server_harness_settings_path(fleet: &FleetState) -> Option<PathBuf> {
    if cfg!(test) {
        crate::fleet::store_util::sibling(
            fleet.cfg.token_store_path.as_deref(),
            "harness_settings.json",
        )
    } else {
        Some(harness_agent::settings::default_settings_path())
    }
}

fn load_settings_for_hub(hub: &TelegramHub) -> HarnessSettings {
    match server_harness_settings_path(&hub.core.fleet) {
        Some(path) => load_settings_from(&path),
        None => HarnessSettings::default(),
    }
}

fn telegram_descriptor(key: &str) -> Option<&'static SettingDescriptor> {
    let normalized = key.trim().to_ascii_lowercase();
    setting_descriptor(&normalized).filter(|d| d.supports(SettingSurface::Telegram))
}

fn valid_telegram_keys_summary() -> String {
    descriptors_for_surface(SettingSurface::Telegram)
        .iter()
        .map(|d| d.key)
        .collect::<Vec<_>>()
        .join(", ")
}

fn reject_key_error(key: &str) -> String {
    let normalized = key.trim().to_ascii_lowercase();
    let valid = valid_telegram_keys_summary();
    if setting_descriptor(&normalized).is_some() {
        format!("Setting `{key}` is not editable via /settings. Valid keys: {valid}")
    } else {
        format!("Unknown setting `{key}`. Valid keys: {valid}")
    }
}

fn applies_label(applies: SettingApplies) -> &'static str {
    match applies {
        SettingApplies::Live => "live",
        SettingApplies::NextSession => "next_session",
        SettingApplies::Restart => "restart",
    }
}

fn format_default(default: SettingDefault) -> String {
    match default {
        SettingDefault::Bool(b) => b.to_string(),
        SettingDefault::Int(n) => n.to_string(),
        SettingDefault::Str("") | SettingDefault::Unset => "(unset)".to_string(),
        SettingDefault::Str(s) => s.to_string(),
    }
}

fn format_value(value: Option<Value>) -> String {
    match value {
        None | Some(Value::Null) => "(unset)".to_string(),
        Some(Value::String(s)) if s.is_empty() => "(unset)".to_string(),
        Some(Value::String(s)) => redact_secrets(&s),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => redact_secrets(&other.to_string()),
    }
}

fn usage_html() -> String {
    format!(
        "Usage:\n\
         <code>/settings [list|show]</code>\n\
         <code>/settings &lt;key&gt;</code>\n\
         <code>/settings set &lt;key&gt; &lt;value&gt;</code>\n\
         <code>/settings &lt;key&gt; &lt;value&gt;</code>\n\
         <code>/settings reset &lt;key&gt;</code>\n\
         Valid keys: <code>{}</code>",
        escape_html(&valid_telegram_keys_summary())
    )
}

fn parse_set_mutation(key: &str, value_parts: &[&str]) -> Result<ParsedSettingsCmd, String> {
    if value_parts.is_empty() {
        return Err(format!("Usage: /settings set {key} <value>"));
    }
    let desc = telegram_descriptor(key).ok_or_else(|| reject_key_error(key))?;
    let raw_val = value_parts.join(" ");
    let parsed =
        parse_text_value(desc, SettingSurface::Telegram, &raw_val).map_err(|e| e.to_string())?;
    let summary = match &parsed {
        None => format!("settings reset {}", desc.key),
        Some(_) => format!("settings set {} {}", desc.key, redact_secrets(&raw_val)),
    };
    Ok(ParsedSettingsCmd::Mutate {
        key: desc.key,
        value_json: parsed.map(|v| v.to_string()),
        summary,
    })
}

/// Parses and validates `/settings <args>` using `SettingSurface::Telegram` descriptors.
pub(crate) fn parse_settings_args(raw: &str) -> Result<ParsedSettingsCmd, String> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    match parts.as_slice() {
        [] => Ok(ParsedSettingsCmd::ListAll),
        [single] if single.eq_ignore_ascii_case("list") || single.eq_ignore_ascii_case("show") => {
            Ok(ParsedSettingsCmd::ListAll)
        }
        [single] if single.eq_ignore_ascii_case("reset") => Err(format!(
            "Usage: /settings reset <key>. Valid keys: {}",
            valid_telegram_keys_summary()
        )),
        [single] if single.eq_ignore_ascii_case("set") => Err(format!(
            "Usage: /settings set <key> <value>. Valid keys: {}",
            valid_telegram_keys_summary()
        )),
        [single] => {
            let desc = telegram_descriptor(single).ok_or_else(|| reject_key_error(single))?;
            Ok(ParsedSettingsCmd::ShowKey(desc.key))
        }
        [cmd, key] if cmd.eq_ignore_ascii_case("reset") => {
            let desc = telegram_descriptor(key).ok_or_else(|| reject_key_error(key))?;
            Ok(ParsedSettingsCmd::Mutate {
                key: desc.key,
                value_json: None,
                summary: format!("settings reset {}", desc.key),
            })
        }
        [cmd, ..] if cmd.eq_ignore_ascii_case("reset") => {
            Err("Usage: /settings reset <key>".to_string())
        }
        [cmd, key, rest @ ..] if cmd.eq_ignore_ascii_case("set") => parse_set_mutation(key, rest),
        [cmd, ..] if cmd.eq_ignore_ascii_case("list") || cmd.eq_ignore_ascii_case("show") => {
            Err("Usage: /settings [list|show]".to_string())
        }
        [key, rest @ ..] => parse_set_mutation(key, rest),
    }
}

/// Renders all Telegram-editable settings grouped by schema section.
pub(crate) fn format_settings_list_html(settings: &HarnessSettings) -> String {
    let descriptors = descriptors_for_surface(SettingSurface::Telegram);
    let mut sections: Vec<&'static str> = Vec::new();
    for desc in &descriptors {
        if !sections.contains(&desc.section) {
            sections.push(desc.section);
        }
    }

    let mut out = String::from("<b>Harness Settings</b>");
    for section in sections {
        out.push_str(&format!(
            "\n\n<b>{}</b>",
            escape_html(&redact_secrets(section))
        ));
        for desc in descriptors.iter().filter(|d| d.section == section) {
            let effective = format_value(effective_json_value(desc, settings, false));
            let default = format_default(desc.default);
            let human = if desc.human_only { ", human-only" } else { "" };
            let extra = match desc.kind {
                SettingKind::Enum { options } => format!(
                    "\n  options: <code>{}</code>",
                    escape_html(&redact_secrets(&options.join(" | ")))
                ),
                SettingKind::Int { min, max, .. } => {
                    format!("\n  range: <code>{min}..={max}</code>")
                }
                SettingKind::Bool => "\n  options: <code>on | off</code>".to_string(),
                SettingKind::Str { .. } | SettingKind::Structured => String::new(),
            };
            out.push_str(&format!(
                "\n• <code>{}</code> — {} = <code>{}</code> (default: <code>{}</code>, {}{}){}",
                escape_html(&redact_secrets(desc.key)),
                escape_html(&redact_secrets(desc.label)),
                escape_html(&redact_secrets(&effective)),
                escape_html(&redact_secrets(&default)),
                escape_html(applies_label(desc.applies)),
                human,
                extra
            ));
        }
    }
    out.push_str(
        "\n\n<i>Use <code>/settings &lt;key&gt;</code>, \
         <code>/settings set &lt;key&gt; &lt;value&gt;</code>, or \
         <code>/settings reset &lt;key&gt;</code>.</i>",
    );
    out
}

/// Renders details for one Telegram-editable setting descriptor.
pub(crate) fn format_setting_detail_html(
    settings: &HarnessSettings,
    desc: &SettingDescriptor,
) -> String {
    let effective = format_value(effective_json_value(desc, settings, false));
    let default = format_default(desc.default);
    let human = if desc.human_only { " (human-only)" } else { "" };
    let domain_line = match desc.kind {
        SettingKind::Bool => "Options: <code>on | off</code>".to_string(),
        SettingKind::Enum { options } => format!(
            "Options: <code>{}</code>",
            escape_html(&redact_secrets(&options.join(" | ")))
        ),
        SettingKind::Int { min, max, .. } => format!("Range: <code>{min}..={max}</code>"),
        SettingKind::Str { max_len } => {
            format!("Max length: <code>{max_len}</code> bytes (no whitespace)")
        }
        SettingKind::Structured => "Type: structured".to_string(),
    };
    let key_html = escape_html(&redact_secrets(desc.key));
    format!(
        "<b><code>{key_html}</code></b> — {}\n\
         {}\n\
         Value: <code>{}</code>\n\
         Default: <code>{}</code>\n\
         Applies: <code>{}</code>{human}\n\
         {domain_line}\n\
         Set: <code>/settings set {key_html} &lt;value&gt;</code>\n\
         Reset: <code>/settings reset {key_html}</code>",
        escape_html(&redact_secrets(desc.label)),
        escape_html(&redact_secrets(desc.help)),
        escape_html(&redact_secrets(&effective)),
        escape_html(&redact_secrets(&default)),
        escape_html(applies_label(desc.applies)),
    )
}

pub(crate) async fn handle_settings(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    reply_to: i64,
    args: &str,
) {
    if !is_private_admin_dm(principal) {
        let _ = hub
            .send_html(
                principal.chat_id,
                principal.thread_id,
                Some(reply_to),
                "<code>/settings</code> is restricted to private Admin DMs.".to_string(),
                None,
            )
            .await;
        return;
    }

    let parsed = match parse_settings_args(args) {
        Ok(p) => p,
        Err(msg) => {
            let html = format!("{}\n\n{}", escape_html(&redact_secrets(&msg)), usage_html());
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
            return;
        }
    };

    match parsed {
        ParsedSettingsCmd::ListAll => {
            let settings = load_settings_for_hub(hub);
            let html = format_settings_list_html(&settings);
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
        }
        ParsedSettingsCmd::ShowKey(key) => {
            let Some(desc) = telegram_descriptor(key) else {
                return;
            };
            let settings = load_settings_for_hub(hub);
            let html = format_setting_detail_html(&settings, desc);
            let _ = hub
                .send_html(
                    principal.chat_id,
                    principal.thread_id,
                    Some(reply_to),
                    html,
                    None,
                )
                .await;
        }
        ParsedSettingsCmd::Mutate {
            key,
            value_json,
            summary,
        } => {
            let Some(desc) = telegram_descriptor(key) else {
                return;
            };
            let action_line = match value_json.as_deref() {
                None => "Action: <code>reset to default</code>".to_string(),
                Some(raw) => {
                    let display = serde_json::from_str::<Value>(raw)
                        .ok()
                        .map(|v| format_value(Some(v)))
                        .unwrap_or_else(|| redact_secrets(raw));
                    format!(
                        "New value: <code>{}</code>",
                        escape_html(&redact_secrets(&display))
                    )
                }
            };
            let human_note = if desc.human_only {
                "\n⚠️ <i>Human-only policy setting — confirm carefully.</i>"
            } else {
                ""
            };
            let html = format!(
                "<b>Confirm harness setting change</b>\n\
                 <code>/{}</code>\n\
                 Key: <code>{}</code> ({})\n\
                 {action_line}\n\
                 Applies: <code>{}</code>{human_note}",
                escape_html(&redact_secrets(&summary)),
                escape_html(&redact_secrets(desc.key)),
                escape_html(&redact_secrets(desc.label)),
                escape_html(applies_label(desc.applies)),
            );
            post_step_up_confirm(
                hub,
                principal,
                Some(reply_to),
                PendingAction::HarnessSetting {
                    key: key.to_string(),
                    value_json,
                },
                summary,
                html,
            )
            .await;
        }
    }
}

/// Validates and atomically applies one Telegram-editable setting patch to `path`.
pub(crate) fn execute_settings_patch_at(
    path: &Path,
    key: &str,
    value_json: Option<&str>,
) -> Result<String, String> {
    let desc = telegram_descriptor(key).ok_or_else(|| reject_key_error(key))?;
    let patch = match value_json {
        None => None,
        Some(raw) => {
            let val: Value = serde_json::from_str(raw)
                .map_err(|e| format!("Invalid JSON value for `{}`: {e}", desc.key))?;
            Some(val)
        }
    };
    let updated = patch_json_setting_in_file(path, desc, SettingSurface::Telegram, patch)
        .map_err(|e| redact_secrets(&format!("{e:#}")))?;
    let outcome = if value_json.is_none() {
        "reset to default".to_string()
    } else {
        let effective = format_value(effective_json_value(desc, &updated, false));
        format!("updated to `{}`", redact_secrets(&effective))
    };
    Ok(format!(
        "Setting `{}` {} (applies: {}).",
        desc.key,
        outcome,
        applies_label(desc.applies)
    ))
}

/// Executes a confirmed `/settings` mutation after re-verifying private Admin DM authorization.
pub(crate) async fn execute_settings_action(
    hub: &Arc<TelegramHub>,
    principal: &TgPrincipal,
    key: String,
    value_json: Option<String>,
) -> String {
    if !is_private_admin_dm(principal) {
        hub.core.audit.denied(
            "tg.settings",
            principal.audit_actor(),
            None,
            json!({ "reason": "not_private_admin_dm" }),
            "restricted to private Admin DM",
        );
        return "Denied: /settings mutations require a private Admin DM.".to_string();
    }

    let Some(desc) = telegram_descriptor(&key) else {
        let msg = redact_secrets(&reject_key_error(&key));
        hub.core.audit.denied(
            "tg.settings",
            principal.audit_actor(),
            None,
            json!({ "key": redact_secrets(&key), "reason": "not_editable" }),
            "setting not editable on telegram",
        );
        return format!("Denied: {msg}");
    };

    let Some(path) = server_harness_settings_path(&hub.core.fleet) else {
        return "Failed: harness settings path is not configured.".to_string();
    };

    match execute_settings_patch_at(&path, desc.key, value_json.as_deref()) {
        Ok(msg) => {
            hub.core.audit.ok(
                "tg.settings",
                principal.audit_actor(),
                None,
                json!({ "key": desc.key, "reset": value_json.is_none() }),
            );
            redact_secrets(&msg)
        }
        Err(err) => {
            let clean = redact_secrets(&err);
            hub.core.audit.error(
                "tg.settings",
                principal.audit_actor(),
                None,
                json!({ "key": desc.key }),
                &clean,
            );
            format!("Failed: {clean}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_agent::backends::selection::settings_ids;

    fn mk_principal(level: AdminLevel, chat_id: i64, user_id: i64) -> TgPrincipal {
        TgPrincipal {
            user_id,
            user_name: "alice".to_string(),
            chat_id,
            thread_id: None,
            level,
            toolset: harness_core::tools::Toolset::Admin,
            static_admin: false,
        }
    }

    #[test]
    fn parse_settings_args_derives_keys_and_options_from_schema() {
        assert_eq!(parse_settings_args("").unwrap(), ParsedSettingsCmd::ListAll);
        assert_eq!(
            parse_settings_args("list").unwrap(),
            ParsedSettingsCmd::ListAll
        );
        assert_eq!(
            parse_settings_args("show").unwrap(),
            ParsedSettingsCmd::ListAll
        );

        for desc in descriptors_for_surface(SettingSurface::Telegram) {
            assert_eq!(
                parse_settings_args(desc.key).unwrap(),
                ParsedSettingsCmd::ShowKey(desc.key)
            );
            assert_eq!(
                parse_settings_args(&desc.key.to_ascii_uppercase()).unwrap(),
                ParsedSettingsCmd::ShowKey(desc.key)
            );
            assert!(matches!(
                parse_settings_args(&format!("reset {}", desc.key)).unwrap(),
                ParsedSettingsCmd::Mutate {
                    key,
                    value_json: None,
                    ..
                } if key == desc.key
            ));
        }

        for id in settings_ids() {
            let expected = (id != "auto").then(|| json!(id).to_string());
            assert!(matches!(
                parse_settings_args(&format!("default_backend {id}")).unwrap(),
                ParsedSettingsCmd::Mutate {
                    key: "default_backend",
                    value_json,
                    ..
                } if value_json == expected
            ));
            assert!(matches!(
                parse_settings_args(&format!("set default_backend {id}")).unwrap(),
                ParsedSettingsCmd::Mutate {
                    key: "default_backend",
                    value_json,
                    ..
                } if value_json == expected
            ));
        }
        assert!(parse_settings_args("default_backend bogus").is_err());
        assert!(parse_settings_args("default_backend opencode-acp").is_err());
        assert!(parse_settings_args("default_backend gemini").is_err());

        assert!(matches!(
            parse_settings_args("subagent_default_backend auto").unwrap(),
            ParsedSettingsCmd::Mutate {
                key: "subagent_default_backend",
                value_json: Some(val),
                ..
            } if val == "\"auto\""
        ));
        assert!(matches!(
            parse_settings_args("subagent_default_backend default").unwrap(),
            ParsedSettingsCmd::Mutate {
                key: "subagent_default_backend",
                value_json: None,
                ..
            }
        ));

        assert!(matches!(
            parse_settings_args("compact_stale_ttl_secs 45").unwrap(),
            ParsedSettingsCmd::Mutate {
                key: "compact_stale_ttl_secs",
                value_json: Some(val),
                ..
            } if val == "45"
        ));
        assert!(parse_settings_args("compact_stale_ttl_secs -1").is_err());

        for denied in [
            "custom_backends",
            "trusted_skill_dirs",
            "account_isolation",
            "show_thoughts",
        ] {
            assert!(parse_settings_args(denied).is_err(), "{denied} show");
            assert!(
                parse_settings_args(&format!("reset {denied}")).is_err(),
                "{denied} reset"
            );
            assert!(
                parse_settings_args(&format!("set {denied} x")).is_err(),
                "{denied} set"
            );
        }
        assert!(parse_settings_args("nonexistent_key").is_err());
    }

    #[test]
    fn format_settings_list_renders_schema_s8_backends_and_redacts_secrets() {
        let secret = "mht_0123456789abcdef";
        let settings = HarnessSettings {
            default_model: Some(secret.to_string()),
            ..Default::default()
        };
        let html = format_settings_list_html(&settings);
        for desc in descriptors_for_surface(SettingSurface::Telegram) {
            assert!(html.contains(desc.key), "missing key {}", desc.key);
            assert!(
                html.contains(&escape_html(desc.label)),
                "missing label {}",
                desc.label
            );
        }
        for id in settings_ids() {
            assert!(html.contains(id), "missing S8 backend option {id}");
        }
        assert!(!html.contains(secret), "secret leaked in list HTML");

        let model_desc = setting_descriptor("default_model").unwrap();
        let detail = format_setting_detail_html(&settings, model_desc);
        assert!(!detail.contains(secret), "secret leaked in detail HTML");
    }

    #[test]
    fn execute_settings_patch_at_preserves_unknown_keys_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "design": { "theme": "ocean" },
                "future_key": [1, 2, 3],
            }))
            .unwrap(),
        )
        .unwrap();

        let msg = execute_settings_patch_at(&path, "compact_stale_ttl_secs", Some("45")).unwrap();
        assert!(msg.contains("compact_stale_ttl_secs"));
        assert!(msg.contains("next_session"));

        let loaded = load_settings_from(&path);
        assert_eq!(loaded.compact_stale_ttl_secs, Some(45));
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["design"], json!({ "theme": "ocean" }));
        assert_eq!(raw["future_key"], json!([1, 2, 3]));
        assert_eq!(raw["compact_stale_ttl_secs"], json!(45));

        execute_settings_patch_at(&path, "subagent_default_backend", Some("\"auto\"")).unwrap();
        assert_eq!(
            load_settings_from(&path)
                .subagent_default_backend
                .as_deref(),
            Some("auto")
        );

        execute_settings_patch_at(&path, "compact_stale_ttl_secs", None).unwrap();
        assert_eq!(load_settings_from(&path).compact_stale_ttl_secs, None);
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(raw.get("compact_stale_ttl_secs").is_none());
        assert_eq!(raw["design"], json!({ "theme": "ocean" }));
        assert_eq!(raw["future_key"], json!([1, 2, 3]));
        assert_eq!(raw["subagent_default_backend"], json!("auto"));

        execute_settings_patch_at(&path, "subagent_default_backend", None).unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(raw.get("subagent_default_backend").is_none());
        assert_eq!(raw["design"], json!({ "theme": "ocean" }));
        assert_eq!(raw["future_key"], json!([1, 2, 3]));

        let before = std::fs::read_to_string(&path).unwrap();
        for denied in [
            ("account_isolation", Some("\"strict\"")),
            ("custom_backends", Some("{}")),
            ("trusted_skill_dirs", Some("[]")),
            ("show_thoughts", Some("true")),
        ] {
            assert!(
                execute_settings_patch_at(&path, denied.0, denied.1).is_err(),
                "{} must be rejected",
                denied.0
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn private_admin_dm_gate_rejects_groups_and_non_admins() {
        assert!(is_private_admin_dm(&mk_principal(
            AdminLevel::Admin,
            123,
            123
        )));
        assert!(!is_private_admin_dm(&mk_principal(
            AdminLevel::Operator,
            123,
            123
        )));
        assert!(!is_private_admin_dm(&mk_principal(
            AdminLevel::Viewer,
            123,
            123
        )));
        assert!(!is_private_admin_dm(&mk_principal(
            AdminLevel::Admin,
            -100123,
            123
        )));
        assert!(!is_private_admin_dm(&mk_principal(AdminLevel::Admin, 0, 0)));
        assert!(!is_private_admin_dm(&mk_principal(
            AdminLevel::Admin,
            456,
            123
        )));
    }
}
