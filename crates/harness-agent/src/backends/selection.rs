//! Backend choices for settings, session caps, and agent help.

use super::{account_family, auto_backends, find_backend, preset_id, role_id};
use crate::accounts::AccountBackend;
use crate::config::BackendPreset;
use crate::tools::roles::{const_join_parts, const_parts_len};

/// Normalizes a backend token from a role or subagent settings command.
pub fn settings_role_id(raw: &str) -> Option<&'static str> {
    if raw.trim() != raw {
        return None;
    }
    let provider = find_backend(raw)?;
    let preset = provider.preset();
    if matches!(preset, BackendPreset::Agy | BackendPreset::Claude)
        && !raw.eq_ignore_ascii_case(provider.id())
    {
        return None;
    }
    role_id(preset)
}

/// Normalizes a backend name to a session cap key, falling back to custom.
pub fn cap_id(raw: &str) -> &'static str {
    let raw = raw.trim();
    find_backend(raw)
        .and_then(|provider| {
            let preset = provider.preset();
            if matches!(preset, BackendPreset::Agy | BackendPreset::OpenCode)
                && !raw.eq_ignore_ascii_case(provider.id())
            {
                return None;
            }
            role_id(preset)
        })
        .unwrap_or_else(|| preset_id(BackendPreset::Custom))
}

/// Returns session cap keys in settings display order.
pub fn cap_ids() -> Vec<&'static str> {
    [
        BackendPreset::Claude,
        BackendPreset::OpenCode,
        BackendPreset::Agy,
        BackendPreset::Custom,
        BackendPreset::Codex,
    ]
    .into_iter()
    .map(preset_id)
    .collect()
}

/// Returns backend IDs in agent help display order.
pub fn agent_help_ids() -> Vec<&'static str> {
    [
        BackendPreset::Agy,
        BackendPreset::Claude,
        BackendPreset::ClaudeAdapter,
        BackendPreset::OpenCode,
        BackendPreset::Codex,
        BackendPreset::Gemini,
        BackendPreset::Custom,
    ]
    .into_iter()
    .map(preset_id)
    .collect()
}

/// Returns backend choices for the Neovim settings editor.
pub fn settings_ids() -> Vec<&'static str> {
    std::iter::once("auto")
        .chain(auto_backends().into_iter().map(|provider| provider.id()))
        .collect()
}

/// Returns reasoning choices for the Neovim settings editor.
pub fn settings_levels() -> Vec<&'static str> {
    let mut levels = vec!["auto"];
    for provider in auto_backends() {
        for &level in provider.default_reasoning_levels() {
            if !matches!(level, "default" | "minimal" | "ultra" | "persistent")
                && !levels.contains(&level)
            {
                levels.push(level);
            }
        }
    }
    levels
}

/// Normalizes a Telegram account command family token using the backend catalog.
pub fn telegram_account_family(raw: &str) -> Option<AccountBackend> {
    if raw.trim() != raw || raw.is_empty() {
        return None;
    }
    for provider in auto_backends() {
        let Some(family) = account_family(provider.preset()) else {
            continue;
        };
        if raw.eq_ignore_ascii_case(family.label()) || raw.eq_ignore_ascii_case(provider.id()) {
            return Some(family);
        }
        if !provider.id().eq_ignore_ascii_case(family.label())
            && provider
                .aliases()
                .iter()
                .any(|alias| raw.eq_ignore_ascii_case(alias))
        {
            return Some(family);
        }
    }
    None
}

/// Returns account families that can be added remotely, in display order.
pub fn remote_account_families() -> Vec<AccountBackend> {
    let mut families = Vec::new();
    for provider in auto_backends() {
        let Some(family) = account_family(provider.preset()) else {
            continue;
        };
        if !family.requires_local_device_login() && !families.contains(&family) {
            families.push(family);
        }
    }
    families
}

/// External agent CLI examples used by the agent help and tool descriptions.
pub const EXTERNAL_CLI_EXAMPLES: &str = {
    const PARTS: &[&str] = &[
        super::gemini::AGY_CLI_EXAMPLES,
        ", ",
        super::claude::CLAUDE_CLI_EXAMPLES,
        ", ",
        super::codex::CODEX_CLI_EXAMPLES,
    ];
    const LEN: usize = const_parts_len(PARTS);
    const BYTES: [u8; LEN] = const_join_parts::<LEN>(PARTS);
    match std::str::from_utf8(&BYTES) {
        Ok(examples) => examples,
        Err(_) => panic!("external CLI examples must be valid UTF-8"),
    }
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_cap_aliases_match_legacy_grammar() {
        for (raw, settings, cap) in [
            ("AGY", Some("agy"), "agy"),
            ("gemini", Some("agy"), "agy"),
            ("gemini-acp", Some("agy"), "agy"),
            ("claude", Some("claude"), "claude"),
            ("claude-adapter", Some("claude"), "claude"),
            ("claude-agent-acp", Some("claude"), "claude"),
            ("claude-acp", None, "claude"),
            ("opencode", Some("opencode"), "opencode"),
            ("opencode-acp", Some("opencode"), "custom"),
            ("codex", Some("codex"), "codex"),
            ("CoDeX-ACP", Some("codex"), "codex"),
            ("  CoDeX-ACP\t", None, "codex"),
            ("antigravity", None, "custom"),
            ("open-code", None, "custom"),
            ("chatgpt", None, "custom"),
            ("custom", None, "custom"),
            ("auto", None, "custom"),
            ("unknown", None, "custom"),
            ("", None, "custom"),
        ] {
            assert_eq!(settings_role_id(raw), settings, "settings: {raw:?}");
            assert_eq!(cap_id(raw), cap, "session cap: {raw:?}");
        }
    }

    #[test]
    fn choices_keep_legacy_display_order() {
        assert_eq!(cap_ids(), ["claude", "opencode", "agy", "custom", "codex"]);
        assert_eq!(
            agent_help_ids(),
            [
                "agy",
                "claude",
                "claude-adapter",
                "opencode",
                "codex",
                "gemini",
                "custom",
            ]
        );
        assert_eq!(
            settings_ids(),
            ["auto", "claude", "agy", "opencode", "codex"]
        );
        assert_eq!(
            settings_levels(),
            ["auto", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn external_cli_examples_keep_legacy_spelling() {
        assert_eq!(
            EXTERNAL_CLI_EXAMPLES,
            "`agy -p`, `claude -p`, `codex -p`, `codex exec`"
        );
    }

    #[test]
    fn account_family_helpers_match_legacy_grammar() {
        assert!(!AccountBackend::Claude.requires_local_device_login());
        assert!(!AccountBackend::Agy.requires_local_device_login());
        assert!(AccountBackend::Chatgpt.requires_local_device_login());
        assert_eq!(
            remote_account_families(),
            [AccountBackend::Claude, AccountBackend::Agy]
        );

        for (raw, expected) in [
            ("claude", Some(AccountBackend::Claude)),
            ("CLAUDE", Some(AccountBackend::Claude)),
            ("agy", Some(AccountBackend::Agy)),
            ("AgY", Some(AccountBackend::Agy)),
            ("chatgpt", Some(AccountBackend::Chatgpt)),
            ("ChatGPT", Some(AccountBackend::Chatgpt)),
            ("codex", Some(AccountBackend::Chatgpt)),
            ("CODEX", Some(AccountBackend::Chatgpt)),
            ("codex-acp", Some(AccountBackend::Chatgpt)),
            ("CoDeX-ACP", Some(AccountBackend::Chatgpt)),
            ("gemini", None),
            ("gemini-acp", None),
            ("antigravity", None),
            ("claude-acp", None),
            ("claude-adapter", None),
            ("claude-agent-acp", None),
            ("opencode", None),
            ("opencode-acp", None),
            ("custom", None),
            ("unknown", None),
            ("", None),
            (" claude ", None),
        ] {
            assert_eq!(telegram_account_family(raw), expected, "family: {raw:?}");
        }
    }
}
