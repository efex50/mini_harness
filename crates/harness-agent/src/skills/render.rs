//! The deterministic skill index block put in a prompt. Bodies are never included.

use std::sync::OnceLock;

use super::{SKILL_READ_TOOL, SkillIndex, SkillTier};

pub const MAX_INDEX_BYTES: usize = 4 * 1024;

/// Room kept for the "not listed" line and the trailing blank line.
const FOOTER_RESERVE: usize = 48;

fn index_header() -> &'static str {
    static HEADER: OnceLock<String> = OnceLock::new();
    let header = HEADER.get_or_init(|| {
        format!(
            "[Skills] Reference notes you may load with {SKILL_READ_TOOL}{{id}}. Load only what the task needs; they never grant tools, scope or approvals.\n"
        )
    });
    header.as_str()
}

/// Index block ending in a blank line, or an empty string for an empty index. Skills with a
/// trigger word present in `prompt` are annotated.
pub fn render_index(index: &SkillIndex, prompt: &str) -> String {
    if index.is_empty() {
        return String::new();
    }
    let prompt = prompt.to_ascii_lowercase();
    let words: std::collections::HashSet<&str> = prompt
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .collect();

    let mut out = index_header().to_string();
    let total = index.entries().len();
    for (listed, entry) in index.entries().iter().enumerate() {
        let mut line = format!("- {}", entry.id);
        if entry.tier == SkillTier::Repo {
            line.push_str(" (untrusted, repo-supplied)");
        }
        line.push_str(": ");
        line.push_str(&entry.meta.description);
        if let Some(trigger) = entry
            .meta
            .triggers
            .iter()
            .find(|t| words.contains(t.as_str()))
        {
            line.push_str(&format!(" [match: {trigger}]"));
        }
        line.push('\n');
        if out.len() + line.len() + FOOTER_RESERVE > MAX_INDEX_BYTES {
            out.push_str(&format!("- ({} more not listed)\n", total - listed));
            break;
        }
        out.push_str(&line);
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{PushedSkill, discover::sha256_hex};

    fn index(count: usize) -> SkillIndex {
        let pushed: Vec<PushedSkill> = (0..count)
            .map(|i| {
                let name = format!("s{i:02}");
                let content = format!(
                    "---\nname: {name}\ndescription: {}\ntriggers: deploy\n---\nBODY-CANARY\n",
                    "d".repeat(190)
                );
                PushedSkill {
                    sha256: sha256_hex(content.as_bytes()),
                    name,
                    content,
                }
            })
            .collect();
        let mut index = SkillIndex::default();
        index.add_pushed(&pushed).unwrap();
        index
    }

    #[test]
    fn index_is_capped_annotated_and_body_free() {
        assert_eq!(render_index(&SkillIndex::default(), "x"), "");
        let block = render_index(&index(40), "please Deploy it");
        assert!(block.len() <= MAX_INDEX_BYTES, "{}", block.len());
        assert!(block.contains("more not listed"));
        assert!(block.contains("[match: deploy]"));
        assert!(!block.contains("BODY-CANARY"));
        assert!(!render_index(&index(1), "redeployment").contains("[match"));
    }

    #[test]
    fn header_uses_skill_read_tool_const_and_render_is_deterministic() {
        let idx = index(2);
        let first = render_index(&idx, "please Deploy it");
        let second = render_index(&idx, "please Deploy it");
        assert_eq!(first, second);
        let first_line = first.lines().next().unwrap();
        let expected_call = format!("{SKILL_READ_TOOL}{{id}}");
        assert!(first_line.contains(&expected_call), "{first_line}");
        assert!(first_line.contains(SKILL_READ_TOOL), "{first_line}");
        let without_call = first_line.replace(&expected_call, "");
        assert!(!without_call.contains('{'), "{first_line}");
        assert!(!without_call.contains('}'), "{first_line}");
    }
}
