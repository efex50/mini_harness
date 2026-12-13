pub mod claude;
pub mod codex;
pub mod gemini;
pub mod opencode;

use std::collections::HashSet;

use crate::acp::types::ModelInfo;
use crate::config::BackendPreset;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogModel {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub reasoning_levels: &'static [&'static str],
}

pub trait BackendProvider: Send + Sync {
    fn preset(&self) -> BackendPreset;
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str];
    fn default_models(&self) -> &'static [CatalogModel];
    fn default_reasoning_levels(&self) -> &'static [&'static str];
    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        if let Some(id) = model_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some(model) = self
                .default_models()
                .iter()
                .find(|m| m.id.eq_ignore_ascii_case(id))
        {
            return model.reasoning_levels;
        }
        self.default_reasoning_levels()
    }
    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)>;
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn all_backends() -> Vec<&'static dyn BackendProvider> {
    vec![
        &gemini::AGY_BACKEND,
        &gemini::GEMINI_BACKEND,
        &claude::CLAUDE_BACKEND,
        &claude::CLAUDE_ADAPTER_BACKEND,
        &opencode::OPENCODE_BACKEND,
        &codex::CODEX_BACKEND,
    ]
}

pub fn picker_backends() -> Vec<&'static dyn BackendProvider> {
    vec![
        &gemini::AGY_BACKEND,
        &claude::CLAUDE_BACKEND,
        &codex::CODEX_BACKEND,
    ]
}

pub fn provider_for(preset: BackendPreset) -> Option<&'static dyn BackendProvider> {
    match preset {
        BackendPreset::Agy => Some(&gemini::AGY_BACKEND),
        BackendPreset::Gemini => Some(&gemini::GEMINI_BACKEND),
        BackendPreset::Claude => Some(&claude::CLAUDE_BACKEND),
        BackendPreset::ClaudeAdapter => Some(&claude::CLAUDE_ADAPTER_BACKEND),
        BackendPreset::OpenCode => Some(&opencode::OPENCODE_BACKEND),
        BackendPreset::Codex => Some(&codex::CODEX_BACKEND),
        BackendPreset::Custom => None,
    }
}

pub fn find_backend(name: &str) -> Option<&'static dyn BackendProvider> {
    let needle = name.trim();
    if needle.is_empty() {
        return None;
    }
    all_backends().into_iter().find(|provider| {
        provider.id().eq_ignore_ascii_case(needle)
            || provider
                .aliases()
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(needle))
    })
}

pub fn catalog_models_for(preset: BackendPreset) -> Vec<ModelInfo> {
    let Some(provider) = provider_for(preset) else {
        return Vec::new();
    };
    provider
        .default_models()
        .iter()
        .map(|model| ModelInfo {
            id: model.id.to_string(),
            name: model.name.to_string(),
            description: Some(model.description.to_string()),
        })
        .collect()
}

pub fn merge_models(live: Vec<ModelInfo>, preset: BackendPreset) -> Vec<ModelInfo> {
    if !live.is_empty() {
        let mut seen: HashSet<String> = HashSet::new();
        return live
            .into_iter()
            .filter(|m| seen.insert(m.id.to_ascii_lowercase()))
            .collect();
    }
    catalog_models_for(preset)
}

fn map_reasoning_levels(levels: &[&str]) -> Vec<ModelInfo> {
    levels
        .iter()
        .map(|lvl| ModelInfo {
            id: (*lvl).to_string(),
            name: (*lvl).to_string(),
            description: None,
        })
        .collect()
}

pub fn reasoning_levels_for(preset: BackendPreset, model_id: Option<&str>) -> Vec<ModelInfo> {
    let Some(provider) = provider_for(preset) else {
        return Vec::new();
    };
    map_reasoning_levels(provider.reasoning_levels_for_model(model_id))
}

pub fn default_reasoning_levels_for(preset: BackendPreset) -> Vec<ModelInfo> {
    let Some(provider) = provider_for(preset) else {
        return Vec::new();
    };
    map_reasoning_levels(provider.default_reasoning_levels())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_lookup_and_picker_backends() {
        assert_eq!(all_backends().len(), 6);

        let picker_ids: Vec<&str> = picker_backends().iter().map(|b| b.id()).collect();
        assert_eq!(picker_ids, vec!["agy", "claude", "codex"]);

        assert_eq!(find_backend("agy").unwrap().preset(), BackendPreset::Agy);
        assert_eq!(
            find_backend("ANTIGRAVITY").unwrap().preset(),
            BackendPreset::Agy
        );
        assert_eq!(
            find_backend("gemini-acp").unwrap().preset(),
            BackendPreset::Gemini
        );
        assert_eq!(
            find_backend("Claude-ACP").unwrap().preset(),
            BackendPreset::Claude
        );
        assert_eq!(
            find_backend("claude-agent-acp").unwrap().preset(),
            BackendPreset::ClaudeAdapter
        );
        assert_eq!(
            find_backend("opencode").unwrap().preset(),
            BackendPreset::OpenCode
        );
        assert_eq!(
            find_backend("OpenCode-ACP").unwrap().preset(),
            BackendPreset::OpenCode
        );
        assert_eq!(find_backend("opencode").unwrap().id(), "opencode");
        assert!(find_backend("custom").is_none());
        assert!(find_backend("unknown").is_none());

        assert!(provider_for(BackendPreset::Custom).is_none());
        assert_eq!(provider_for(BackendPreset::Gemini).unwrap().id(), "gemini");
        assert_eq!(
            provider_for(BackendPreset::OpenCode).unwrap().id(),
            "opencode"
        );
    }

    #[test]
    fn catalog_models_include_expected_entries() {
        let agy_ids: Vec<String> = catalog_models_for(BackendPreset::Agy)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(agy_ids.contains(&"gemini-4-neon".to_string()));
        assert!(agy_ids.contains(&"gemini-4-hydrogen".to_string()));

        let gemini_ids: Vec<String> = catalog_models_for(BackendPreset::Gemini)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(agy_ids, gemini_ids);

        let claude_ids: Vec<String> = catalog_models_for(BackendPreset::Claude)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(claude_ids.contains(&"opus".to_string()));
        assert!(claude_ids.contains(&"sonnet".to_string()));

        let adapter_ids: Vec<String> = catalog_models_for(BackendPreset::ClaudeAdapter)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(claude_ids, adapter_ids);

        let opencode_ids: Vec<String> = catalog_models_for(BackendPreset::OpenCode)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(opencode_ids.contains(&"opencode/big-pickle".to_string()));
        assert!(opencode_ids.iter().all(|id| id.starts_with("opencode/")));

        assert!(catalog_models_for(BackendPreset::Custom).is_empty());
    }

    #[test]
    fn merge_models_prefers_live_and_falls_back_to_catalog() {
        let live = vec![
            ModelInfo {
                id: "gemini-4-neon".to_string(),
                name: "Live Neon".to_string(),
                description: Some("From ACP".to_string()),
            },
            ModelInfo {
                id: "GEMINI-4-NEON".to_string(),
                name: "Duplicate Neon".to_string(),
                description: None,
            },
            ModelInfo {
                id: "custom-live".to_string(),
                name: "Custom Live".to_string(),
                description: None,
            },
        ];

        let merged = merge_models(live, BackendPreset::Agy);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gemini-4-neon", "custom-live"]);
        assert_eq!(merged[0].name, "Live Neon");

        let fallback = merge_models(Vec::new(), BackendPreset::Claude);
        assert!(fallback.iter().any(|m| m.id == "opus"));
        assert!(fallback.iter().any(|m| m.id == "sonnet"));
    }

    #[test]
    fn reasoning_levels_for_models_and_backends() {
        let level_ids = |preset, model| -> Vec<String> {
            reasoning_levels_for(preset, model)
                .into_iter()
                .map(|m| m.id)
                .collect()
        };

        assert_eq!(
            level_ids(BackendPreset::Agy, Some("gemini-3.8-flash")),
            vec!["low", "medium", "high"]
        );
        assert_eq!(
            level_ids(BackendPreset::Agy, Some("gemini-4-neon")),
            vec!["low", "medium", "high", "xhigh"]
        );
        assert!(level_ids(BackendPreset::Agy, Some("gpt-oss-120b-medium")).is_empty());
        assert!(level_ids(BackendPreset::Agy, Some("gemini-pro-orchestrator-neon")).is_empty());
        assert_eq!(
            level_ids(BackendPreset::Claude, Some("opus")),
            vec!["default", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            level_ids(BackendPreset::Claude, Some("claude-opus-4-6")),
            vec!["default", "low", "medium", "high", "max"]
        );
        assert!(level_ids(BackendPreset::Claude, Some("claude-haiku-4-5-20251001")).is_empty());
        assert_eq!(
            level_ids(BackendPreset::OpenCode, Some("opencode/big-pickle")),
            vec![
                "default", "minimal", "low", "medium", "high", "xhigh", "max"
            ]
        );
        assert!(level_ids(BackendPreset::Custom, Some("anything")).is_empty());

        let agy_defaults: Vec<String> = default_reasoning_levels_for(BackendPreset::Agy)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(agy_defaults, vec!["low", "medium", "high"]);
        assert!(default_reasoning_levels_for(BackendPreset::Custom).is_empty());

        let opencode_defaults: Vec<String> = default_reasoning_levels_for(BackendPreset::OpenCode)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            opencode_defaults,
            vec![
                "default", "minimal", "low", "medium", "high", "xhigh", "max"
            ]
        );
    }
}
