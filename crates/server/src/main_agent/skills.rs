//! Operator-managed skills (plan §4.1). The tier comes from the location:
//! `<data>/main_agent/skills/` is `main:` (Main Agent only, never sent to a worker) and
//! `<data>/projects/<id>/skills/` is `project:` (pushed only with that project's tasks).
//! Only the admin HTTP API writes here.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use harness_agent::skills::{
    MAX_SKILLS_PER_DIR, SKILL_FILE, SkillIndex, SkillTier, discover_under, is_valid_skill_name,
    parse_skill,
};
use harness_core::fleet::proto::PushedSkill;
use harness_core::fleet::redact::redact_secrets;
use serde::Serialize;

use super::MainAgentStore;
use crate::fleet::store_util;
use crate::projects::valid_project_id;

pub const MAX_PROJECT_SKILLS: usize = 32;
/// Total `SKILL.md` bytes of one project.
pub const MAX_PROJECT_SKILL_BYTES: usize = 64 * 1024;

const SKILLS_DIR: &str = "skills";

/// Serializes writers so the caps cannot be raced past.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize)]
pub struct SkillView {
    pub name: String,
    pub description: String,
    pub sha256: String,
    /// Complete `SKILL.md` text.
    pub content: String,
}

/// One skills directory: `<store root>/<rel>`.
pub struct SkillDir {
    store: MainAgentStore,
    rel: String,
    tier: SkillTier,
    max_count: usize,
}

fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

type SkillError = (u16, String);

fn internal(err: impl std::fmt::Display) -> SkillError {
    (500, format!("{err}"))
}

impl SkillDir {
    /// `<main_agent root>/skills`.
    pub fn main(main_root: &Path) -> Self {
        Self {
            store: MainAgentStore::new(main_root.to_path_buf()),
            rel: SKILLS_DIR.to_string(),
            tier: SkillTier::Main,
            max_count: MAX_SKILLS_PER_DIR,
        }
    }

    /// `<data>/projects/<project_id>/skills`; `None` for memory-only servers or a bad id.
    pub fn project(token_store: Option<&Path>, project_id: &str) -> Option<Self> {
        if !valid_project_id(project_id) {
            return None;
        }
        let root: PathBuf = store_util::sibling(token_store, "projects")?;
        Some(Self {
            store: MainAgentStore::new(root),
            rel: format!("{project_id}/{SKILLS_DIR}"),
            tier: SkillTier::Project,
            max_count: MAX_PROJECT_SKILLS,
        })
    }

    /// Valid, symlink-free skills of this directory.
    pub fn index(&self) -> SkillIndex {
        if is_symlink(self.store.root()) {
            return SkillIndex::default();
        }
        SkillIndex::new(discover_under(
            self.store.root(),
            Path::new(&self.rel),
            self.tier,
        ))
    }

    pub fn list(&self) -> Vec<SkillView> {
        self.index()
            .entries()
            .iter()
            .filter_map(|entry| {
                let name = entry.meta.name.clone();
                let bytes = self.store.read(&self.file_rel(&name)).ok()??;
                Some(SkillView {
                    description: entry.meta.description.clone(),
                    sha256: sha256_hex(&bytes),
                    content: String::from_utf8(bytes).ok()?,
                    name,
                })
            })
            .collect()
    }

    fn file_rel(&self, name: &str) -> String {
        format!("{}/{name}/{SKILL_FILE}", self.rel)
    }

    /// Validates, redacts and atomically stores one skill.
    pub fn put(&self, name: &str, content: &str) -> Result<SkillView, SkillError> {
        if !is_valid_skill_name(name) {
            return Err((400, "skill name must match [a-z0-9][a-z0-9-]{0,47}".into()));
        }
        let content = redact_secrets(content);
        let parsed = parse_skill(content.as_bytes(), name)
            .map_err(|e| (400, format!("invalid SKILL.md: {e:#}")))?;

        let _guard = WRITE_LOCK.lock().expect("skill lock poisoned");
        let others: Vec<SkillView> = self.list().into_iter().filter(|s| s.name != name).collect();
        if others.len() >= self.max_count {
            return Err((
                409,
                format!("at most {} skills are allowed", self.max_count),
            ));
        }
        if self.tier == SkillTier::Project {
            let total: usize = others.iter().map(|s| s.content.len()).sum();
            if total + content.len() > MAX_PROJECT_SKILL_BYTES {
                return Err((
                    409,
                    format!("project skills exceed {MAX_PROJECT_SKILL_BYTES} bytes"),
                ));
            }
        }
        if is_symlink(self.store.root()) {
            return Err((500, "skill root is a symlink".into()));
        }
        self.store
            .write(&self.file_rel(name), content.as_bytes())
            .map_err(internal)?;
        Ok(SkillView {
            name: name.to_string(),
            description: parsed.meta.description,
            sha256: sha256_hex(content.as_bytes()),
            content,
        })
    }

    /// `Ok(false)` when there is no such skill.
    pub fn delete(&self, name: &str) -> Result<bool, SkillError> {
        if !is_valid_skill_name(name) {
            return Err((400, "invalid skill name".into()));
        }
        let _guard = WRITE_LOCK.lock().expect("skill lock poisoned");
        // Refuse to remove anything reached through a symlinked component.
        let mut path = self.store.root().to_path_buf();
        for part in std::iter::once("")
            .chain(self.rel.split('/'))
            .chain(std::iter::once(name))
        {
            if !part.is_empty() {
                path.push(part);
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err((500, "skill path is not a plain directory".into())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(internal(e)),
            }
        }
        match std::fs::remove_file(path.join(SKILL_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(internal(e)),
        }
        let _ = std::fs::remove_dir(&path);
        Ok(true)
    }
}

/// The wire form of a project's skills. `body` is the complete `SKILL.md` text and `sha256`
/// is its digest, so a worker can feed both straight into `SkillIndex::add_pushed`.
pub fn pushed_for_project(token_store: Option<&Path>, project_id: &str) -> Vec<PushedSkill> {
    let Some(dir) = SkillDir::project(token_store, project_id) else {
        return Vec::new();
    };
    let mut total = 0usize;
    dir.list()
        .into_iter()
        .take(MAX_PROJECT_SKILLS)
        .filter_map(|skill| {
            // Files edited by hand are still bound by the cap.
            if total + skill.content.len() > MAX_PROJECT_SKILL_BYTES {
                return None;
            }
            let meta = parse_skill(skill.content.as_bytes(), &skill.name)
                .ok()?
                .meta;
            total += skill.content.len();
            Some(PushedSkill {
                id: format!("{}:{}", SkillTier::Project.as_str(), skill.name),
                name: skill.name,
                description: meta.description,
                roles: meta.roles,
                triggers: meta.triggers,
                tools: meta.tools,
                sha256: skill.sha256,
                body: skill.content,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str) -> String {
        format!("---\nname: {name}\ndescription: d\n---\nbody of {name}\n")
    }

    #[test]
    fn tiers_stay_separate_and_projects_do_not_leak() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");
        let main = SkillDir::main(&dir.path().join("main_agent"));
        main.put("canary", &doc("canary")).unwrap();
        let a = SkillDir::project(Some(&tokens), "a").unwrap();
        a.put("alpha", &doc("alpha")).unwrap();

        let pushed = pushed_for_project(Some(&tokens), "a");
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].id, "project:alpha");
        assert_eq!(pushed[0].sha256, sha256_hex(pushed[0].body.as_bytes()));
        assert!(pushed_for_project(Some(&tokens), "b").is_empty());
        assert!(pushed_for_project(Some(&tokens), "../main_agent").is_empty());
        assert_eq!(main.index().entries()[0].id, "main:canary");

        assert!(a.put("../x", &doc("x")).is_err());
        assert!(a.put("other", &doc("alpha")).is_err());
        assert!(a.delete("alpha").unwrap());
        assert!(!a.delete("alpha").unwrap());
    }
}
