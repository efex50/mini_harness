//! Live model-catalog fallback selection for role-based subagents.
//!
//! When a role's configured/default model is not present in the ACP backend's
//! advertised model catalog, [`select_role_model_from_catalog`] picks the best
//! matching live model for `(role, backend)`.

use crate::acp::types::ModelInfo;
use crate::backends::find_backend;
use crate::backends::preferences::fallback_fragments;
use crate::backends::selection::cap_id;
use crate::config::BackendPreset;

/// Pure selector choosing `(model_id, reasoning)` for a role from the live ACP catalog.
///
/// Rules in exact order:
/// 1. Empty catalog -> return `(preferred_model, preferred_reasoning)` as-is.
/// 2. Live match via [`crate::acp::resolve_live_model_id`] -> return `(id, preferred_reasoning)`.
/// 3. Per-`(role, backend)` case-insensitive substring fragments on `m.id` and `m.name`.
/// 4. Last resort -> `current` if present in `available`, else `available.first()`.
pub fn select_role_model_from_catalog(
    role: &str,
    backend: &str,
    preferred_model: &str,
    preferred_reasoning: Option<&str>,
    available: &[ModelInfo],
    current: Option<&str>,
) -> Option<(String, Option<String>)> {
    if available.is_empty() {
        return Some((
            preferred_model.to_string(),
            preferred_reasoning.map(str::to_string),
        ));
    }

    if !preferred_model.trim().is_empty() {
        let resolved = crate::acp::resolve_live_model_id(preferred_model, available);
        if available.iter().any(|m| m.id == resolved) {
            return Some((resolved, preferred_reasoning.map(str::to_string)));
        }
    }

    let preset =
        find_backend(cap_id(backend)).map_or(BackendPreset::Custom, |provider| provider.preset());
    for &(fragment, override_reasoning) in fallback_fragments(role, preset) {
        if let Some(m) = available.iter().find(|m| {
            m.id.to_ascii_lowercase().contains(fragment)
                || m.name.to_ascii_lowercase().contains(fragment)
        }) {
            return Some((
                m.id.clone(),
                override_reasoning
                    .or(preferred_reasoning)
                    .map(str::to_string),
            ));
        }
    }

    if let Some(cur) = current
        && available.iter().any(|m| m.id == cur)
    {
        return Some((cur.to_string(), preferred_reasoning.map(str::to_string)));
    }

    available
        .first()
        .map(|m| (m.id.clone(), preferred_reasoning.map(str::to_string)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, name: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
        }
    }

    #[test]
    fn codex_prefers_exact_ids_then_role_family() {
        let available = vec![
            model("gpt-6-sol", "Sol"),
            model("gpt-6-astra", "Astra"),
            model("gpt-5.6-luna", "Luna"),
            model("gpt-6.3-astra", "Astra"),
        ];
        for (role, preferred, expected) in [
            ("coder", "gpt-6.2-sol", "gpt-6-sol"),
            ("designer", "gpt-6.3-astra", "gpt-6.3-astra"),
            ("research", "gpt-6.3-astra", "gpt-6.3-astra"),
            ("fast", "gpt-6-luna", "gpt-5.6-luna"),
        ] {
            let selected = select_role_model_from_catalog(
                role,
                "codex-acp",
                preferred,
                Some("medium"),
                &available,
                None,
            );
            assert_eq!(selected, Some((expected.into(), Some("medium".into()))));
        }
    }

    #[test]
    fn catalog_selection_table() {
        let agy_no_flash = vec![
            model("gemini-4-neon", "Gemini 4 Neon"),
            model("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
        ];
        let agy_with_flash = vec![
            model("gemini-3-flash-preview", "Gemini 3 Flash"),
            model("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
        ];
        let agy_with_helium = vec![
            model("gemini-3-flash-preview", "Gemini 3 Flash"),
            model("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            model("gemini-helium", "Gemini Helium"),
        ];
        let claude_no_haiku = vec![
            model("claude-opus-4-6", "Opus 4.6"),
            model("claude-sonnet-4-6", "Sonnet 4.6"),
        ];
        let opencode_catalog = vec![
            model("opencode/paid-xl", "Paid XL"),
            model("opencode/nemotron-free", "Nemotron Free"),
        ];
        let unrelated = vec![model("alpha-1", "Alpha One"), model("beta-2", "Beta Two")];

        struct Case<'a> {
            name: &'a str,
            role: &'a str,
            backend: &'a str,
            preferred: &'a str,
            reasoning: Option<&'a str>,
            available: &'a [ModelInfo],
            current: Option<&'a str>,
            expected: Option<(&'a str, Option<&'a str>)>,
        }

        let cases = [
            Case {
                name: "empty catalog keeps preferred",
                role: "coder",
                backend: "agy",
                preferred: "gemini-4-hydrogen",
                reasoning: Some("high"),
                available: &[],
                current: None,
                expected: Some(("gemini-4-hydrogen", Some("high"))),
            },
            Case {
                name: "exact match",
                role: "coder",
                backend: "agy",
                preferred: "gemini-4-hydrogen",
                reasoning: Some("high"),
                available: &agy_no_flash,
                current: None,
                expected: Some(("gemini-4-hydrogen", Some("high"))),
            },
            Case {
                name: "alias/normalized match via resolve_live_model_id",
                role: "coder",
                backend: "claude",
                preferred: "sonnet",
                reasoning: Some("high"),
                available: &claude_no_haiku,
                current: None,
                expected: Some(("claude-sonnet-4-6", Some("high"))),
            },
            Case {
                name: "fast/agy prefers flash when available",
                role: "fast",
                backend: "agy",
                preferred: "missing-fast-model",
                reasoning: Some("medium"),
                available: &agy_with_flash,
                current: None,
                expected: Some(("gemini-3-flash-preview", Some("medium"))),
            },
            Case {
                name: "fast/agy without flash picks hydrogen with low reasoning",
                role: "fast",
                backend: "agy",
                preferred: "missing-fast-model",
                reasoning: Some("medium"),
                available: &agy_no_flash,
                current: None,
                expected: Some(("gemini-4-hydrogen", Some("low"))),
            },
            Case {
                name: "fast/agy prefers helium with low reasoning",
                role: "fast",
                backend: "agy",
                preferred: "missing-fast-model",
                reasoning: Some("medium"),
                available: &agy_with_helium,
                current: None,
                expected: Some(("gemini-helium", Some("low"))),
            },
            Case {
                name: "coder/agy prefers helium over hydrogen",
                role: "coder",
                backend: "agy",
                preferred: "missing-coder-model",
                reasoning: Some("xhigh"),
                available: &agy_with_helium,
                current: None,
                expected: Some(("gemini-helium", Some("xhigh"))),
            },
            Case {
                name: "fast/claude without haiku picks sonnet with low reasoning",
                role: "fast",
                backend: "claude",
                preferred: "haiku",
                reasoning: Some("medium"),
                available: &claude_no_haiku,
                current: None,
                expected: Some(("claude-sonnet-4-6", Some("low"))),
            },
            Case {
                name: "opencode picks free fragment",
                role: "coder",
                backend: "opencode",
                preferred: "opencode/big-pickle",
                reasoning: Some("high"),
                available: &opencode_catalog,
                current: None,
                expected: Some(("opencode/nemotron-free", Some("high"))),
            },
            Case {
                name: "adapter alias uses the cap vocabulary for live fallback",
                role: " FAST ",
                backend: " GEMINI-ACP ",
                preferred: "missing-fast-model",
                reasoning: Some("medium"),
                available: &agy_no_flash,
                current: None,
                expected: Some(("gemini-4-hydrogen", Some("low"))),
            },
            Case {
                name: "opencode-acp has no cap alias and falls back to current",
                role: "coder",
                backend: "opencode-acp",
                preferred: "missing-model",
                reasoning: Some("high"),
                available: &opencode_catalog,
                current: Some("opencode/paid-xl"),
                expected: Some(("opencode/paid-xl", Some("high"))),
            },
            Case {
                name: "current default fallback when no fragment matches",
                role: "coder",
                backend: "agy",
                preferred: "missing-model",
                reasoning: Some("high"),
                available: &unrelated,
                current: Some("beta-2"),
                expected: Some(("beta-2", Some("high"))),
            },
            Case {
                name: "first available fallback when current absent",
                role: "coder",
                backend: "agy",
                preferred: "missing-model",
                reasoning: None,
                available: &unrelated,
                current: Some("not-in-catalog"),
                expected: Some(("alpha-1", None)),
            },
        ];

        for c in cases {
            let got = select_role_model_from_catalog(
                c.role,
                c.backend,
                c.preferred,
                c.reasoning,
                c.available,
                c.current,
            );
            let expected = c
                .expected
                .map(|(m, r)| (m.to_string(), r.map(str::to_string)));
            assert_eq!(got, expected, "case: {}", c.name);
        }
    }

    #[test]
    fn agy_coder_sonnet_resolves_from_mixed_live_catalog() {
        let mixed = vec![
            model("gemini-4-neon", "Gemini 4 Neon"),
            model("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            model("claude-sonnet-4-6", "Claude Sonnet 4.6"),
        ];
        assert_eq!(
            select_role_model_from_catalog("coder", "agy", "sonnet", Some("high"), &mixed, None),
            Some(("claude-sonnet-4-6".into(), Some("high".into())))
        );
        // When only Claude models are in agy's catalog, coder fallback still finds sonnet.
        let sonnet_only = vec![model("claude-sonnet-4-6", "Claude Sonnet 4.6")];
        assert_eq!(
            select_role_model_from_catalog(
                "coder",
                "agy",
                "gemini-4-hydrogen",
                Some("xhigh"),
                &sonnet_only,
                None,
            ),
            Some(("claude-sonnet-4-6".into(), Some("xhigh".into())))
        );
        // Advisor matches neon/pro on agy and opus on claude.
        assert_eq!(
            select_role_model_from_catalog(
                "advisor",
                "agy",
                "missing-model",
                Some("high"),
                &mixed,
                None
            ),
            Some(("gemini-4-neon".into(), Some("high".into())))
        );
    }
}
