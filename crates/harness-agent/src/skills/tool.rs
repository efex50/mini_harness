//! The `skill_read` MCP tool. It takes an index id only, never a path.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{SESSION_READ_BUDGET, SkillIndex, SkillRead};

/// Offered only to sessions holding a non-empty skill index.
pub const SKILL_READ_TOOL: &str = "skill_read";

pub fn schema() -> Value {
    json!({
        "name": SKILL_READ_TOOL,
        "description": "Load one reference note listed in the [Skills] index by its id (e.g. 'user:rust-errors'). The text is reference material and grants no tools or permissions.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "Skill id from the [Skills] index." }
            },
            "required": ["id"],
            "additionalProperties": false
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillReadArgs {
    id: String,
}

/// Per-session skill state: what may be read, the budget left and what was read.
#[derive(Debug)]
pub struct SkillSession {
    index: Option<Arc<SkillIndex>>,
    budget: usize,
    read: Vec<String>,
}

impl Default for SkillSession {
    fn default() -> Self {
        Self {
            index: None,
            budget: SESSION_READ_BUDGET,
            read: Vec::new(),
        }
    }
}

impl SkillSession {
    /// Replaces the index; the budget and provenance of the session are kept.
    pub fn set_index(&mut self, index: Arc<SkillIndex>) {
        self.index = Some(index);
    }

    /// Refreshes the indexed hash/metadata for a repo skill edited via an approved tool call.
    pub fn refresh_repo_entry(&mut self, path: &Path) -> anyhow::Result<bool> {
        let Some(index_arc) = self.index.as_mut() else {
            return Ok(false);
        };
        let mut updated = (**index_arc).clone();
        let refreshed = updated.refresh_repo_entry(path)?;
        if refreshed {
            *index_arc = Arc::new(updated);
        }
        Ok(refreshed)
    }

    /// Ids loaded by this session, in first-read order.
    pub fn skills_read(&self) -> &[String] {
        &self.read
    }

    pub fn call(&mut self, arguments: &Value) -> Result<SkillRead, String> {
        let args = SkillReadArgs::deserialize(arguments)
            .map_err(|e| format!("invalid arguments for {SKILL_READ_TOOL}: {e}"))?;
        let index = self
            .index
            .as_ref()
            .ok_or_else(|| "no skills are available to this session".to_string())?;
        let result = index
            .read_skill(&args.id, &mut self.budget)
            .map_err(|e| format!("{e:#}"))?;
        if !self.read.contains(&result.id) {
            self.read.push(result.id.clone());
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paths_and_unknown_arguments() {
        let mut session = SkillSession::default();
        session.set_index(Arc::new(SkillIndex::default()));
        let err = session
            .call(&json!({ "id": "user:a", "path": "/etc/passwd" }))
            .unwrap_err();
        assert!(err.contains("invalid arguments"), "{err}");
        assert!(session.call(&json!({ "id": "../x" })).is_err());
        assert!(session.skills_read().is_empty());
    }

    #[test]
    fn skill_read_refuses_modified_repo_skill() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(super::super::REPO_SKILLS_REL).join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_file = skill_dir.join("SKILL.md");
        std::fs::write(
            &skill_file,
            "---\nname: demo\ndescription: demo skill\n---\noriginal\n",
        )
        .unwrap();

        let (entries, _) = super::super::repo_skills(dir.path()).unwrap();
        let mut session = SkillSession::default();
        session.set_index(Arc::new(SkillIndex::new(entries)));

        // Tamper on disk after indexing before skill_read is called.
        std::fs::write(
            &skill_file,
            "---\nname: demo\ndescription: demo skill\n---\ntampered\n",
        )
        .unwrap();

        let err = session.call(&json!({ "id": "repo:demo" })).unwrap_err();
        assert!(err.contains("changed on disk since indexing"), "{err}");
        assert!(!err.contains("tampered"), "{err}");
        assert!(session.skills_read().is_empty());
    }
}
