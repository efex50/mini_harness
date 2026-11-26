use std::path::{Component, Path};

pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    ".hg",
    ".svn",
];

#[derive(Debug, Clone)]
struct IgnoreRule {
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    respect_ignore: bool,
    rules: Vec<IgnoreRule>,
}

impl IgnoreMatcher {
    pub fn from_root(root: &Path, respect_ignore: bool) -> Self {
        if !respect_ignore {
            return Self {
                respect_ignore: false,
                rules: Vec::new(),
            };
        }

        let mut rules = Vec::new();
        let gitignore_path = root.join(".gitignore");
        if let Ok(content) = std::fs::read_to_string(&gitignore_path) {
            for line in content.lines() {
                if let Some(rule) = parse_gitignore_line(line) {
                    rules.push(rule);
                }
            }
        }

        Self {
            respect_ignore: true,
            rules,
        }
    }

    pub fn respect_ignore(&self) -> bool {
        self.respect_ignore
    }

    pub fn is_ignored(&self, rel_path: &Path, is_dir: bool) -> bool {
        if !self.respect_ignore {
            return false;
        }

        let segments: Vec<String> = rel_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();

        if segments.is_empty() {
            return false;
        }

        for (idx, seg) in segments.iter().enumerate() {
            let seg_is_dir = idx + 1 < segments.len() || is_dir;
            if seg_is_dir && DEFAULT_IGNORED_DIRS.contains(&seg.as_str()) {
                return true;
            }
        }

        if self.rules.is_empty() {
            return false;
        }

        // Evaluate rules top-down across ancestor directories and finally the target itself.
        // If any ancestor directory ends up ignored, everything beneath it is ignored.
        for depth in 1..=segments.len() {
            let prefix_is_dir = if depth < segments.len() { true } else { is_dir };
            let prefix_str = segments[..depth].join("/");
            let name = &segments[depth - 1];

            let mut ignored = false;
            for rule in &self.rules {
                if rule.dir_only && !prefix_is_dir {
                    continue;
                }
                let matched = if rule.anchored {
                    glob_match(&rule.pattern, &prefix_str)
                } else {
                    glob_match(&rule.pattern, name)
                };
                if matched {
                    ignored = !rule.negated;
                }
            }
            if ignored {
                return true;
            }
        }

        false
    }
}

fn parse_gitignore_line(raw: &str) -> Option<IgnoreRule> {
    let line = raw.trim_end_matches(['\r', '\n']);
    let mut s = line.trim();
    if s.is_empty() || s.starts_with('#') {
        return None;
    }

    let mut negated = false;
    if s.starts_with("\\#") || s.starts_with("\\!") {
        s = &s[1..];
    } else if let Some(rest) = s.strip_prefix('!') {
        negated = true;
        s = rest;
    }

    if s.is_empty() {
        return None;
    }

    let dir_only = if let Some(rest) = s.strip_suffix('/') {
        s = rest;
        true
    } else {
        false
    };

    if s.is_empty() {
        return None;
    }

    let anchored = if let Some(rest) = s.strip_prefix('/') {
        s = rest;
        true
    } else {
        s.contains('/')
    };

    if s.is_empty() {
        return None;
    }

    Some(IgnoreRule {
        pattern: s.to_string(),
        negated,
        dir_only,
        anchored,
    })
}

/// Match `text` against a glob `pattern` supporting `*`, `**`, and `?`.
///
/// - `*` matches zero or more non-`/` characters.
/// - `?` matches any single non-`/` character.
/// - `**/` at a segment boundary matches zero or more directory segments.
/// - `**` matches zero or more characters including `/`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let stride = txt.len() + 1;
    let mut memo = vec![None; (pat.len() + 1) * stride];
    glob_match_memo(&pat, &txt, 0, 0, stride, &mut memo)
}

fn glob_match_memo(
    pat: &[char],
    txt: &[char],
    pi: usize,
    ti: usize,
    stride: usize,
    memo: &mut [Option<bool>],
) -> bool {
    let key = pi * stride + ti;
    if let Some(cached) = memo[key] {
        return cached;
    }

    let res = if pi == pat.len() {
        ti == txt.len()
    } else if pi + 2 < pat.len()
        && pat[pi] == '*'
        && pat[pi + 1] == '*'
        && pat[pi + 2] == '/'
        && (pi == 0 || pat[pi - 1] == '/')
    {
        // `**/` at a segment boundary matches zero segments or one+ segments ending in '/'.
        if glob_match_memo(pat, txt, pi + 3, ti, stride, memo) {
            true
        } else if let Some(rel_slash) = txt[ti..].iter().position(|&c| c == '/') {
            glob_match_memo(pat, txt, pi, ti + rel_slash + 1, stride, memo)
        } else {
            false
        }
    } else if pi + 1 < pat.len() && pat[pi] == '*' && pat[pi + 1] == '*' {
        glob_match_memo(pat, txt, pi + 2, ti, stride, memo)
            || (ti < txt.len() && glob_match_memo(pat, txt, pi, ti + 1, stride, memo))
    } else if pat[pi] == '*' {
        glob_match_memo(pat, txt, pi + 1, ti, stride, memo)
            || (ti < txt.len()
                && txt[ti] != '/'
                && glob_match_memo(pat, txt, pi, ti + 1, stride, memo))
    } else if pat[pi] == '?' {
        ti < txt.len() && txt[ti] != '/' && glob_match_memo(pat, txt, pi + 1, ti + 1, stride, memo)
    } else {
        ti < txt.len()
            && pat[pi] == txt[ti]
            && glob_match_memo(pat, txt, pi + 1, ti + 1, stride, memo)
    };

    memo[key] = Some(res);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_match_handles_wildcards_and_double_star() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/tools/ls.rs"));
        assert!(!glob_match("src/**/*.rs", "tests/ls.rs"));
        assert!(glob_match("**/foo.txt", "foo.txt"));
        assert!(glob_match("**/foo.txt", "a/b/foo.txt"));
        assert!(!glob_match("**/foo.txt", "barfoo.txt"));
        assert!(glob_match("a/**/b/**/c", "a/b/c"));
        assert!(glob_match("a/**/b/**/c", "a/x/y/b/z/c"));
        assert!(glob_match("file-?.txt", "file-1.txt"));
        assert!(!glob_match("file-?.txt", "file-12.txt"));
        assert!(!glob_match("a?c", "a/c"));
        assert!(glob_match("docs/**", "docs/guide/intro.md"));
    }

    #[test]
    fn ignore_matcher_respects_defaults_and_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".gitignore"),
            "# comment\n\n*.log\n!keep.log\n/root_only.txt\nbuild/\ndocs/**/*.pdf\n",
        )
        .unwrap();

        let matcher = IgnoreMatcher::from_root(dir.path(), true);

        // Default ignored dirs
        assert!(matcher.is_ignored(Path::new(".git"), true));
        assert!(matcher.is_ignored(Path::new(".git/HEAD"), false));
        assert!(matcher.is_ignored(Path::new("target"), true));
        assert!(matcher.is_ignored(Path::new("sub/node_modules"), true));
        assert!(matcher.is_ignored(Path::new("__pycache__/x.pyc"), false));
        assert!(matcher.is_ignored(Path::new(".venv"), true));

        // Gitignore patterns & negation
        assert!(matcher.is_ignored(Path::new("app.log"), false));
        assert!(matcher.is_ignored(Path::new("sub/debug.log"), false));
        assert!(!matcher.is_ignored(Path::new("keep.log"), false));
        assert!(!matcher.is_ignored(Path::new("sub/keep.log"), false));

        // Root-anchored
        assert!(matcher.is_ignored(Path::new("root_only.txt"), false));
        assert!(!matcher.is_ignored(Path::new("sub/root_only.txt"), false));

        // Directory-only rule ignores the dir and files inside it, not a plain file with same name
        assert!(matcher.is_ignored(Path::new("build"), true));
        assert!(matcher.is_ignored(Path::new("build/out.o"), false));
        assert!(!matcher.is_ignored(Path::new("build"), false));

        // Nested ** pattern
        assert!(matcher.is_ignored(Path::new("docs/manual.pdf"), false));
        assert!(matcher.is_ignored(Path::new("docs/v1/manual.pdf"), false));
        assert!(!matcher.is_ignored(Path::new("docs/manual.md"), false));

        // Disabled ignore matcher ignores nothing
        let off = IgnoreMatcher::from_root(dir.path(), false);
        assert!(!off.is_ignored(Path::new(".git"), true));
        assert!(!off.is_ignored(Path::new("app.log"), false));
    }
}
