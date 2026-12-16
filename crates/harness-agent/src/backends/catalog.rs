use crate::accounts::AccountBackend;

use super::{BackendProvider, claude, codex, gemini, opencode};

enum Role {
    Primary(u8),
    Adapter(BackendPreset),
}

struct Registration {
    preset: BackendPreset,
    provider: &'static dyn BackendProvider,
    role: Role,
    picker: bool,
    family: Option<AccountBackend>,
}

macro_rules! register_backends {
    ($($(#[$attr:meta])* $preset:ident => ($provider:path, $role:expr, $picker:literal, $family:expr),)*) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
        )]
        #[serde(rename_all = "kebab-case")]
        pub enum BackendPreset {
            $($(#[$attr])* $preset,)*
            Custom,
        }

        static BACKENDS: &[Registration] = &[
            $(Registration {
                preset: BackendPreset::$preset,
                provider: &$provider,
                role: $role,
                picker: $picker,
                family: $family,
            },)*
        ];
    };
}

// Row order defines registration and primary order. Primary ranks define automatic order.
register_backends! {
    Agy => (gemini::AGY_BACKEND, Role::Primary(1), true, Some(AccountBackend::Agy)),
    Gemini => (gemini::GEMINI_BACKEND, Role::Adapter(BackendPreset::Agy), false, Some(AccountBackend::Agy)),
    Claude => (claude::CLAUDE_BACKEND, Role::Primary(0), true, Some(AccountBackend::Claude)),
    ClaudeAdapter => (claude::CLAUDE_ADAPTER_BACKEND, Role::Adapter(BackendPreset::Claude), false, Some(AccountBackend::Claude)),
    OpenCode => (opencode::OPENCODE_BACKEND, Role::Primary(2), false, None),
    #[value(name = "codex", alias = "codex-acp")]
    Codex => (codex::CODEX_BACKEND, Role::Primary(3), true, Some(AccountBackend::Chatgpt)),
}

const CUSTOM_ID: &str = "custom";

fn registration(preset: BackendPreset) -> Option<&'static Registration> {
    BACKENDS.iter().find(|entry| entry.preset == preset)
}

pub fn all_backends() -> Vec<&'static dyn BackendProvider> {
    BACKENDS.iter().map(|entry| entry.provider).collect()
}

pub fn picker_backends() -> Vec<&'static dyn BackendProvider> {
    BACKENDS
        .iter()
        .filter(|entry| entry.picker)
        .map(|entry| entry.provider)
        .collect()
}

pub fn provider_for(preset: BackendPreset) -> Option<&'static dyn BackendProvider> {
    registration(preset).map(|entry| entry.provider)
}

pub fn find_backend(name: &str) -> Option<&'static dyn BackendProvider> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    BACKENDS
        .iter()
        .map(|entry| entry.provider)
        .find(|provider| {
            provider.id().eq_ignore_ascii_case(name)
                || provider
                    .aliases()
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(name))
        })
}

pub fn preset_id(preset: BackendPreset) -> &'static str {
    provider_for(preset).map_or(CUSTOM_ID, |provider| provider.id())
}

pub fn role_id(preset: BackendPreset) -> Option<&'static str> {
    let entry = registration(preset)?;
    Some(match entry.role {
        Role::Primary(_) => entry.provider.id(),
        Role::Adapter(primary) => preset_id(primary),
    })
}

pub fn primary_backends() -> Vec<&'static dyn BackendProvider> {
    BACKENDS
        .iter()
        .filter(|entry| matches!(entry.role, Role::Primary(_)))
        .map(|entry| entry.provider)
        .collect()
}

pub fn auto_backends() -> Vec<&'static dyn BackendProvider> {
    let mut ranked: Vec<_> = BACKENDS
        .iter()
        .filter_map(|entry| match entry.role {
            Role::Primary(rank) => Some((rank, entry.provider)),
            Role::Adapter(_) => None,
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, provider)| provider).collect()
}

pub fn account_family(preset: BackendPreset) -> Option<AccountBackend> {
    registration(preset).and_then(|entry| entry.family)
}

pub fn cli_ids() -> Vec<&'static str> {
    BACKENDS
        .iter()
        .map(|entry| entry.provider.id())
        .chain(std::iter::once(CUSTOM_ID))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use clap::ValueEnum;

    use super::*;
    use crate::config::{HarnessConfig, parse_backend_name};

    #[test]
    fn backend_orders_and_default() {
        let ids = |providers: Vec<&'static dyn BackendProvider>| -> Vec<&'static str> {
            providers
                .into_iter()
                .map(|provider| provider.id())
                .collect()
        };
        assert_eq!(
            ids(all_backends()),
            [
                "agy",
                "gemini",
                "claude",
                "claude-adapter",
                "opencode",
                "codex"
            ]
        );
        assert_eq!(ids(picker_backends()), ["agy", "claude", "codex"]);
        assert_eq!(
            ids(primary_backends()),
            ["agy", "claude", "opencode", "codex"]
        );
        assert_eq!(ids(auto_backends()), ["claude", "agy", "opencode", "codex"]);
        assert_eq!(
            cli_ids(),
            [
                "agy",
                "gemini",
                "claude",
                "claude-adapter",
                "opencode",
                "codex",
                "custom"
            ]
        );
        assert_eq!(HarnessConfig::default().backend, BackendPreset::Agy);
    }

    #[test]
    fn aliases_and_role_ids_match_without_cross_provider_collisions() {
        use BackendPreset::*;

        let cases = [
            (Agy, "agy", ["agy", "antigravity"]),
            (Gemini, "agy", ["gemini", "gemini-acp"]),
            (Claude, "claude", ["claude", "claude-acp"]),
            (
                ClaudeAdapter,
                "claude",
                ["claude-adapter", "claude-agent-acp"],
            ),
            (OpenCode, "opencode", ["opencode", "opencode-acp"]),
            (Codex, "codex", ["codex", "codex-acp"]),
        ];
        let mut owners = HashMap::from([("custom".to_string(), Custom)]);
        for (preset, role, aliases) in cases {
            let provider = provider_for(preset).unwrap();
            assert_eq!(provider.preset(), preset);
            assert_eq!(provider.id(), aliases[0]);
            assert_eq!(provider.aliases(), &aliases);
            assert_eq!(role_id(preset), Some(role));
            for name in std::iter::once(provider.id()).chain(provider.aliases().iter().copied()) {
                if let Some(owner) = owners.insert(name.to_ascii_lowercase(), preset) {
                    assert_eq!(owner, preset, "backend name collision: {name}");
                }
                let input = format!(" {} ", name.to_ascii_uppercase());
                assert_eq!(find_backend(&input).unwrap().preset(), preset);
                assert_eq!(parse_backend_name(&input).unwrap(), preset);
            }
        }
        assert!(provider_for(Custom).is_none());
        assert_eq!(role_id(Custom), None);
        for name in ["custom", "", "unknown", "open-code"] {
            assert!(find_backend(name).is_none());
        }
    }

    #[test]
    fn preset_display_serde_and_clap_round_trip() {
        use BackendPreset::*;

        let cases = [
            (Agy, "agy", "agy"),
            (Gemini, "gemini", "gemini"),
            (Claude, "claude", "claude"),
            (ClaudeAdapter, "claude-adapter", "claude-adapter"),
            (OpenCode, "opencode", "open-code"),
            (Codex, "codex", "codex"),
            (Custom, "custom", "custom"),
        ];
        assert_eq!(
            BackendPreset::value_variants(),
            &[Agy, Gemini, Claude, ClaudeAdapter, OpenCode, Codex, Custom]
        );
        for (preset, id, derived_id) in cases {
            assert_eq!(preset_id(preset), id);
            assert_eq!(preset.to_string(), id);
            assert_eq!(parse_backend_name(id).unwrap(), preset);

            let cli = preset.to_possible_value().unwrap();
            assert_eq!(cli.get_name(), derived_id);
            assert_eq!(BackendPreset::from_str(derived_id, false).unwrap(), preset);

            let json = format!("\"{derived_id}\"");
            assert_eq!(serde_json::to_string(&preset).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<BackendPreset>(&json).unwrap(),
                preset
            );
        }
        assert_eq!(BackendPreset::from_str("codex-acp", false).unwrap(), Codex);
        for name in ["open-code", "chatgpt"] {
            assert!(parse_backend_name(name).is_err());
        }
        for name in ["opencode", "antigravity", "gemini-acp", "claude-agent-acp"] {
            assert!(BackendPreset::from_str(name, false).is_err());
            assert!(serde_json::from_str::<BackendPreset>(&format!("\"{name}\"")).is_err());
        }
        assert!(serde_json::from_str::<BackendPreset>("\"codex-acp\"").is_err());
        assert_eq!(parse_backend_name(" CuStOm ").unwrap(), Custom);
        assert_eq!(
            parse_backend_name(" UNKNOWN ").unwrap_err().to_string(),
            concat!(
                "unknown backend `unknown` (expected one of: ",
                "agy, gemini, claude, claude-adapter, opencode, codex, custom)"
            )
        );
    }

    #[test]
    fn preset_to_account_family_mapping_matches_frozen_table() {
        use BackendPreset::*;

        let all = [Agy, Gemini, Claude, ClaudeAdapter, OpenCode, Codex, Custom];
        assert_eq!(BackendPreset::value_variants(), &all);
        for preset in all {
            let expected = match preset {
                Claude | ClaudeAdapter => Some(AccountBackend::Claude),
                Agy | Gemini => Some(AccountBackend::Agy),
                Codex => Some(AccountBackend::Chatgpt),
                OpenCode | Custom => None,
            };
            assert_eq!(account_family(preset), expected, "{preset}");
            assert_eq!(
                account_family(preset),
                AccountBackend::from_preset(preset),
                "{preset}"
            );
        }
    }
}
