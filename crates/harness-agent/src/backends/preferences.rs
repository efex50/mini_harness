//! Built-in model preferences for roles and advisor sessions.

use super::CatalogModel;
use super::claude::CLAUDE_MODELS;
use super::codex::{CODEX_DEFAULT_EFFORT, CODEX_DEFAULT_MODEL, CODEX_MODELS};
use super::gemini::GEMINI_MODELS;
use super::opencode::OPENCODE_MODELS;
use crate::config::BackendPreset;
use crate::config::BackendPreset::*;

const GEMINI_NEON: &str = catalog_id(GEMINI_MODELS, "gemini-4-neon");
const GEMINI_HELIUM: &str = catalog_id(GEMINI_MODELS, "gemini-helium");
const GEMINI_HYDROGEN: &str = catalog_id(GEMINI_MODELS, "gemini-4-hydrogen");
const CLAUDE_SONNET: &str = catalog_id(CLAUDE_MODELS, "sonnet");
const CLAUDE_OPUS: &str = catalog_id(CLAUDE_MODELS, "opus");
const CLAUDE_HAIKU: &str = catalog_id(CLAUDE_MODELS, "haiku");
const CODEX_SOL: &str = catalog_id(CODEX_MODELS, "gpt-6.2-sol");
const CODEX_LUNA: &str = catalog_id(CODEX_MODELS, "gpt-6-luna");
const OPENCODE_NEMOTRON: &str = catalog_id(OPENCODE_MODELS, "opencode/nemotron-3.5-super-vl-free");
const OPENCODE_BIG_PICKLE: &str = catalog_id(OPENCODE_MODELS, "opencode/big-pickle");
const OPENCODE_DEEPSEEK: &str = catalog_id(OPENCODE_MODELS, "opencode/deepseek-v4.1-flash-free");

// Check exact pinned IDs at compile time regardless of catalog ordering.
const fn catalog_id(mut models: &[CatalogModel], id: &str) -> &'static str {
    let expected = id.as_bytes();
    while let Some((model, rest)) = models.split_first() {
        let actual = model.id.as_bytes();
        if actual.len() == expected.len() {
            let mut matched = 0;
            while matched < expected.len() && actual[matched] == expected[matched] {
                matched += 1;
            }
            if matched == expected.len() {
                return model.id;
            }
        }
        models = rest;
    }
    panic!("role preference model missing from provider catalog");
}

/// Default model and reasoning for an exact role name and primary preset.
pub fn role_default(role: &str, preset: BackendPreset) -> Option<(&'static str, &'static str)> {
    Some(match (role, preset) {
        ("main" | "designer" | "advisor", Agy) => (GEMINI_NEON, "high"),
        ("coder", Agy) => (GEMINI_HELIUM, "xhigh"),
        ("fast", Agy) => (GEMINI_HELIUM, "low"),
        ("research", Agy) => (GEMINI_HYDROGEN, "medium"),

        ("main" | "coder", Claude) => (CLAUDE_SONNET, "high"),
        ("designer" | "advisor", Claude) => (CLAUDE_OPUS, "high"),
        ("fast", Claude) => (CLAUDE_HAIKU, "medium"),
        ("research", Claude) => (CLAUDE_SONNET, "medium"),

        ("main" | "designer" | "advisor", OpenCode) => (OPENCODE_NEMOTRON, "high"),
        ("coder", OpenCode) => (OPENCODE_BIG_PICKLE, "high"),
        ("fast", OpenCode) => (OPENCODE_DEEPSEEK, "medium"),
        ("research", OpenCode) => (OPENCODE_NEMOTRON, "medium"),

        ("main", Codex) => (CODEX_DEFAULT_MODEL, CODEX_DEFAULT_EFFORT),
        ("coder", Codex) => (CODEX_SOL, "high"),
        ("designer" | "advisor", Codex) => (CODEX_DEFAULT_MODEL, "high"),
        ("fast", Codex) => (CODEX_LUNA, "medium"),
        ("research", Codex) => (CODEX_DEFAULT_MODEL, "medium"),

        _ => return None,
    })
}

/// Defaults for an advisor session, including the Gemini and Claude adapter presets.
pub fn advisor_default(preset: BackendPreset) -> (Option<&'static str>, Option<&'static str>) {
    match preset {
        Claude | ClaudeAdapter => (Some(CLAUDE_OPUS), None),
        Agy | Gemini => (Some(GEMINI_NEON), None),
        Codex => (Some(CODEX_DEFAULT_MODEL), Some(CODEX_DEFAULT_EFFORT)),
        OpenCode | Custom => (None, None),
    }
}

/// Ordered live-catalog fragments and optional reasoning overrides for a primary preset.
pub fn fallback_fragments(
    role: &str,
    preset: BackendPreset,
) -> &'static [(&'static str, Option<&'static str>)] {
    match (role.trim().to_ascii_lowercase().as_str(), preset) {
        ("fast", Agy) => &[
            ("helium", Some("low")),
            ("flash", None),
            ("hydrogen", Some("low")),
        ],
        ("fast", Claude) => &[("haiku", None), ("sonnet", Some("low"))],
        ("coder", Agy) => &[
            ("helium", None),
            ("hydrogen", None),
            ("sonnet", None),
            ("pro", None),
        ],
        ("coder" | "research", Claude) => &[("sonnet", None), ("opus", None)],
        ("designer" | "advisor", Agy) => &[("neon", None), ("pro", None), ("hydrogen", None)],
        ("designer" | "advisor", Claude) => &[("opus", None), ("sonnet", None)],
        ("research", Agy) => &[("hydrogen", None), ("neon", None)],
        ("fast", Codex) => &[("luna", None)],
        ("coder", Codex) => &[("sol", None), ("astra", None)],
        ("designer" | "advisor" | "research", Codex) => &[("astra", None)],
        (_, OpenCode) => &[("free", None)],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_defaults_match_legacy_values() {
        let roles = ["main", "coder", "designer", "advisor", "fast", "research"];
        for (preset, expected) in [
            (
                Agy,
                [
                    ("gemini-4-neon", "high"),
                    ("gemini-helium", "xhigh"),
                    ("gemini-4-neon", "high"),
                    ("gemini-4-neon", "high"),
                    ("gemini-helium", "low"),
                    ("gemini-4-hydrogen", "medium"),
                ],
            ),
            (
                Claude,
                [
                    ("sonnet", "high"),
                    ("sonnet", "high"),
                    ("opus", "high"),
                    ("opus", "high"),
                    ("haiku", "medium"),
                    ("sonnet", "medium"),
                ],
            ),
            (
                OpenCode,
                [
                    ("opencode/nemotron-3.5-super-vl-free", "high"),
                    ("opencode/big-pickle", "high"),
                    ("opencode/nemotron-3.5-super-vl-free", "high"),
                    ("opencode/nemotron-3.5-super-vl-free", "high"),
                    ("opencode/deepseek-v4.1-flash-free", "medium"),
                    ("opencode/nemotron-3.5-super-vl-free", "medium"),
                ],
            ),
            (
                Codex,
                [
                    ("gpt-6.3-astra", "medium"),
                    ("gpt-6.2-sol", "high"),
                    ("gpt-6.3-astra", "high"),
                    ("gpt-6.3-astra", "high"),
                    ("gpt-6-luna", "medium"),
                    ("gpt-6.3-astra", "medium"),
                ],
            ),
        ] {
            for (role, preference) in roles.into_iter().zip(expected) {
                assert_eq!(
                    role_default(role, preset),
                    Some(preference),
                    "{role} {preset:?}"
                );
            }
            assert_eq!(role_default("unknown", preset), None);
            assert_eq!(role_default(" Main ", preset), None);
        }
        for preset in [Gemini, ClaudeAdapter, Custom] {
            for role in roles {
                assert_eq!(role_default(role, preset), None, "{role} {preset:?}");
                assert!(
                    fallback_fragments(role, preset).is_empty(),
                    "{role} {preset:?}"
                );
            }
        }
    }

    #[test]
    fn advisor_defaults_match_legacy_values() {
        for (preset, expected) in [
            (Agy, (Some("gemini-4-neon"), None)),
            (Gemini, (Some("gemini-4-neon"), None)),
            (Claude, (Some("opus"), None)),
            (ClaudeAdapter, (Some("opus"), None)),
            (Codex, (Some("gpt-6.3-astra"), Some("medium"))),
            (OpenCode, (None, None)),
            (Custom, (None, None)),
        ] {
            assert_eq!(advisor_default(preset), expected, "{preset:?}");
        }
    }

    #[test]
    fn fallback_preserves_fragment_order_and_reasoning_overrides() {
        assert_eq!(
            fallback_fragments(" FAST ", Agy),
            &[
                ("helium", Some("low")),
                ("flash", None),
                ("hydrogen", Some("low"))
            ]
        );
        assert_eq!(
            fallback_fragments("fast", Claude),
            &[("haiku", None), ("sonnet", Some("low"))]
        );
        assert_eq!(
            fallback_fragments("coder", Codex),
            &[("sol", None), ("astra", None)]
        );
        assert_eq!(fallback_fragments("unknown", OpenCode), &[("free", None)]);
        assert!(fallback_fragments("main", Codex).is_empty());
    }
}
