//! Role-isolated skills (plan §4.1): trust from location, index-only injection and lazy
//! `skill_read{id}`. Skills are reference text; nothing in them is ever executed.

use std::future::Future;
use std::sync::Arc;

mod discover;
mod parse;
mod render;
#[cfg(test)]
mod tests;
mod tool;

pub use discover::{
    MAX_SKILLS_PER_DIR, PushedSkill, REPO_SKILLS_REL, SESSION_READ_BUDGET, SKILL_FILE, SkillEntry,
    SkillIndex, SkillRead, discover_dir, discover_under, repo_skills, trust_key, user_skills_dir,
};
pub use parse::{
    MAX_BODY_BYTES, ParsedSkill, SKILL_ROLES, SkillMeta, is_valid_skill_name, parse_skill, sanitize,
};
pub use render::{MAX_INDEX_BYTES, render_index};
pub use tool::{SKILL_READ_TOOL, SkillSession, schema};

/// Where a skill came from, which is the only source of its trust level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillTier {
    Main,
    Project,
    User,
    Repo,
}

impl SkillTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Project => "project",
            Self::User => "user",
            Self::Repo => "repo",
        }
    }
}

tokio::task_local! {
    static OPENING_SKILLS: Option<Arc<SkillIndex>>;
}

/// Sessions opened inside `fut` are offered `skill_read` over `index`. MCP tool lists are fixed
/// when a session opens, so this must wrap the connect call; follow it with
/// `AcpSession::set_skill_index` to place the index block.
pub async fn with_skill_index<F: Future>(index: Option<Arc<SkillIndex>>, fut: F) -> F::Output {
    OPENING_SKILLS.scope(index, fut).await
}

pub fn current_skill_index() -> Option<Arc<SkillIndex>> {
    OPENING_SKILLS.try_with(Clone::clone).ok().flatten()
}
