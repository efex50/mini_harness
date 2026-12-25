use anyhow::Context;

use crate::backends::{BackendProvider, CatalogModel};
use crate::config::{BackendPreset, split_command_line};

macro_rules! agy_id {
    () => {
        "agy"
    };
}

pub const AGY_ID: &str = agy_id!();
pub const AGY_CLI_EXAMPLES: &str = concat!("`", agy_id!(), " -p`");

pub const GEMINI_XHIGH_REASONING_LEVELS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const GEMINI_STANDARD_REASONING_LEVELS: &[&str] = &["low", "medium", "high"];

pub const GEMINI_MODELS: &[CatalogModel] = &[
    CatalogModel {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        description: "Flagship reasoning & coding model",
        reasoning_levels: GEMINI_XHIGH_REASONING_LEVELS,
    },
    CatalogModel {
        id: "gemini-helium",
        name: "Gemini Helium",
        description: "Default coder and fast-role model",
        reasoning_levels: GEMINI_XHIGH_REASONING_LEVELS,
    },
    CatalogModel {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        description: "Fast, lightweight coding model",
        reasoning_levels: GEMINI_XHIGH_REASONING_LEVELS,
    },
    CatalogModel {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        description: "Balanced Gemini 4 model",
        reasoning_levels: GEMINI_STANDARD_REASONING_LEVELS,
    },
    CatalogModel {
        id: "gemini-4-argon",
        name: "Gemini 4 Argon",
        description: "Compact Gemini 4 model",
        reasoning_levels: GEMINI_STANDARD_REASONING_LEVELS,
    },
    CatalogModel {
        id: "gemini-3.8-flash",
        name: "Gemini 3.8 Flash",
        description: "Low-latency Gemini Flash model",
        reasoning_levels: GEMINI_STANDARD_REASONING_LEVELS,
    },
];

pub fn gemini_reasoning_levels_for_model(model_id: Option<&str>) -> &'static [&'static str] {
    let Some(raw) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return GEMINI_STANDARD_REASONING_LEVELS;
    };
    if let Some(model) = GEMINI_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(raw))
    {
        return model.reasoning_levels;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("gemini-pro-orchestrator") || lower == "gpt-oss-120b-medium" {
        return &[];
    }
    if matches!(lower.as_str(), "claude-opus-5-5" | "claude-sonnet-5-5") {
        return GEMINI_STANDARD_REASONING_LEVELS;
    }
    GEMINI_STANDARD_REASONING_LEVELS
}

pub struct AgyBackend;
pub struct GeminiBackend;

pub static AGY_BACKEND: AgyBackend = AgyBackend;
pub static GEMINI_BACKEND: GeminiBackend = GeminiBackend;

impl BackendProvider for AgyBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::Agy
    }

    fn id(&self) -> &'static str {
        AGY_ID
    }

    fn display_name(&self) -> &'static str {
        "Antigravity / Gemini (agy)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &[AGY_ID, "antigravity"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        GEMINI_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        GEMINI_STANDARD_REASONING_LEVELS
    }

    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        gemini_reasoning_levels_for_model(model_id)
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        Ok(("agy".into(), vec!["acp".into(), "--stdio".into()]))
    }
}

impl BackendProvider for GeminiBackend {
    fn preset(&self) -> BackendPreset {
        BackendPreset::Gemini
    }

    fn id(&self) -> &'static str {
        "gemini"
    }

    fn display_name(&self) -> &'static str {
        "Gemini ACP (gemini)"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["gemini", "gemini-acp"]
    }

    fn default_models(&self) -> &'static [CatalogModel] {
        GEMINI_MODELS
    }

    fn default_reasoning_levels(&self) -> &'static [&'static str] {
        GEMINI_STANDARD_REASONING_LEVELS
    }

    fn reasoning_levels_for_model(&self, model_id: Option<&str>) -> &'static [&'static str] {
        gemini_reasoning_levels_for_model(model_id)
    }

    fn resolve_command(&self) -> anyhow::Result<(String, Vec<String>)> {
        let gemini_acp_cmd = std::env::var("GEMINI_ACP_CMD").ok();
        resolve_gemini_command_with_env(gemini_acp_cmd.as_deref())
    }
}

pub(crate) fn resolve_gemini_command_with_env(
    gemini_acp_cmd: Option<&str>,
) -> anyhow::Result<(String, Vec<String>)> {
    if let Some(cmd) = gemini_acp_cmd
        && !cmd.trim().is_empty()
    {
        return split_command_line(cmd).context("invalid GEMINI_ACP_CMD");
    }
    Ok(("agy".into(), vec!["acp".into(), "--stdio".into()]))
}
