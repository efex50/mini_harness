use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::WorkspaceGuard;
use super::ignore::{IgnoreMatcher, glob_match};

const BINARY_CHECK_BYTES: usize = 8192;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const OMITTED_COUNT_CAP: usize = 10_000;

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// Pattern to search for inside text files (plain substring by default, or regular expression when regex=true; case-insensitive by default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// File path glob filter (e.g. '*.rs', 'src/**/*.rs').
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// Directory or file path relative to the workspace root (default '.').
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Perform case-sensitive matching for query (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_sensitive: Option<bool>,
    /// Treat query as a regular expression instead of a plain substring (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex: Option<bool>,
    /// Number of surrounding context lines to include before and after each match in grep mode (0..=10, default 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 10))]
    pub context_lines: Option<usize>,
    /// In grep mode, return matching relative file paths with match counts instead of matching lines (default false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_only: Option<bool>,
    /// Maximum matches or files to return (1..=500, default 50).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 500))]
    pub max_results: Option<usize>,
    /// Respect .gitignore and default ignored directories (default true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respect_ignore: Option<bool>,
}

/// CLI form of `search`; the remaining [`SearchArgs`] fields stay MCP-only.
#[derive(Debug, Clone, clap::Args)]
pub struct SearchCliArgs {
    #[arg(long)]
    pub query: Option<String>,
    #[arg(long)]
    pub glob: Option<String>,
    #[arg(long)]
    pub path: Option<String>,
    #[arg(long, default_value_t = false)]
    pub case_sensitive: bool,
    #[arg(long)]
    pub max_results: Option<usize>,
    #[arg(long, default_value_t = false)]
    pub regex: bool,
    #[arg(short = 'C', long = "context")]
    pub context_lines: Option<usize>,
    #[arg(long, default_value_t = false)]
    pub files_only: bool,
}

impl SearchCliArgs {
    pub fn into_args(self) -> SearchArgs {
        SearchArgs {
            query: self.query,
            glob: self.glob,
            path: self.path,
            case_sensitive: Some(self.case_sensitive),
            regex: Some(self.regex),
            context_lines: self.context_lines,
            files_only: Some(self.files_only),
            max_results: self.max_results,
            respect_ignore: None,
        }
    }
}

pub fn run_search(guard: &WorkspaceGuard, args: SearchArgs) -> anyhow::Result<String> {
    let query = args.query.as_deref().filter(|s| !s.is_empty());
    let glob = args
        .glob
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if query.is_none() && glob.is_none() {
        bail!("search requires at least one of 'query' or 'glob'");
    }

    let raw_path = args
        .path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(".");
    let start_path = guard.resolve_existing(raw_path)?;
    guard.check_not_secret(&start_path, raw_path)?;
    let case_sensitive = args.case_sensitive.unwrap_or(false);
    let use_regex = args.regex.unwrap_or(false);
    let context_lines = args.context_lines.unwrap_or(0).clamp(0, 10);
    let files_only = args.files_only.unwrap_or(false);
    let max_results = args.max_results.unwrap_or(50).clamp(1, 500);
    let respect_ignore = args.respect_ignore.unwrap_or(true);
    let limits = super::tool_output_limits();
    let max_line_chars = limits.search_max_line_chars.max(1);
    let max_bytes = limits.search_max_bytes;

    let compiled_regex = if let (true, Some(q)) = (use_regex, query) {
        Some(MiniRegex::compile(q, case_sensitive)?)
    } else {
        None
    };

    let matcher = IgnoreMatcher::from_root(guard.root(), respect_ignore);
    let normalized_glob = glob.map(|g| g.replace('\\', "/"));

    let mut files: Vec<(std::path::PathBuf, String)> = Vec::new();
    let start_meta = std::fs::symlink_metadata(&start_path)
        .with_context(|| format!("failed to stat {}", start_path.display()))?;

    if start_meta.is_file() {
        let rel = guard.display_rel(&start_path).replace('\\', "/");
        let name = start_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rel);
        let rel_from_start = Some(name);
        if normalized_glob
            .as_deref()
            .is_none_or(|g| matches_glob(g, &rel, rel_from_start, name))
        {
            files.push((start_path.clone(), rel));
        }
    } else if start_meta.is_dir() {
        collect_files(
            guard,
            &start_path,
            &start_path,
            &matcher,
            normalized_glob.as_deref(),
            &mut files,
        )?;
    }

    files.sort_by(|a, b| a.1.cmp(&b.1));

    if let Some(q) = query {
        let q_lower = (!case_sensitive && compiled_regex.is_none()).then(|| q.to_lowercase());
        let mut results: Vec<String> = Vec::new();
        let mut match_count_total: usize = 0;
        let mut omitted: usize = 0;
        let mut has_emitted_hunk = false;

        for (file_path, rel) in &files {
            if omitted >= OMITTED_COUNT_CAP {
                break;
            }
            let Ok(meta) = std::fs::metadata(file_path) else {
                continue;
            };
            if meta.len() > MAX_GREP_FILE_BYTES {
                continue;
            }
            let Ok(mut file) = File::open(file_path) else {
                continue;
            };
            if is_binary_prefix(&mut file).unwrap_or(true) {
                continue;
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            if file.read_to_end(&mut bytes).is_err() {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };

            if files_only {
                let mut file_matches = 0usize;
                for raw_line in text.lines() {
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                    if line_matches(
                        line,
                        q,
                        case_sensitive,
                        q_lower.as_deref(),
                        compiled_regex.as_ref(),
                    ) {
                        file_matches += 1;
                    }
                }
                if file_matches > 0 {
                    if results.len() < max_results {
                        let noun = if file_matches == 1 {
                            "match"
                        } else {
                            "matches"
                        };
                        results.push(format!("{rel} ({file_matches} {noun})"));
                    } else {
                        omitted += 1;
                    }
                }
                continue;
            }

            if context_lines == 0 {
                for (idx, raw_line) in text.lines().enumerate() {
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                    if line_matches(
                        line,
                        q,
                        case_sensitive,
                        q_lower.as_deref(),
                        compiled_regex.as_ref(),
                    ) {
                        if match_count_total < max_results {
                            let snippet = truncate_chars(line, max_line_chars);
                            results.push(format!("{rel}:{}: {snippet}", idx + 1));
                            match_count_total += 1;
                        } else {
                            omitted += 1;
                            if omitted >= OMITTED_COUNT_CAP {
                                break;
                            }
                        }
                    }
                }
                continue;
            }

            // Context-lines mode: collect matching line indices within cap, then merge into hunks.
            let lines: Vec<&str> = text
                .lines()
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            let mut matched_indices: Vec<usize> = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                if line_matches(
                    line,
                    q,
                    case_sensitive,
                    q_lower.as_deref(),
                    compiled_regex.as_ref(),
                ) {
                    if match_count_total < max_results {
                        matched_indices.push(idx);
                        match_count_total += 1;
                    } else {
                        omitted += 1;
                        if omitted >= OMITTED_COUNT_CAP {
                            break;
                        }
                    }
                }
            }

            if matched_indices.is_empty() {
                continue;
            }

            let mut hunks: Vec<(usize, usize)> = Vec::new();
            for &m_idx in &matched_indices {
                let start = m_idx.saturating_sub(context_lines);
                let end = (m_idx + context_lines).min(lines.len() - 1);
                if let Some((_, prev_end)) = hunks.last_mut()
                    && start <= *prev_end + 1
                {
                    *prev_end = (*prev_end).max(end);
                    continue;
                }
                hunks.push((start, end));
            }

            for (h_start, h_end) in hunks {
                if has_emitted_hunk {
                    results.push("--".to_string());
                }
                has_emitted_hunk = true;
                for (idx, line) in lines.iter().enumerate().take(h_end + 1).skip(h_start) {
                    let snippet = truncate_chars(line, max_line_chars);
                    if line_matches(
                        line,
                        q,
                        case_sensitive,
                        q_lower.as_deref(),
                        compiled_regex.as_ref(),
                    ) {
                        results.push(format!("{rel}:{}: {snippet}", idx + 1));
                    } else {
                        results.push(format!("{rel}-{}- {snippet}", idx + 1));
                    }
                }
            }
        }

        if results.is_empty() {
            return Ok(enforce_output_limit(
                format_no_match_message(q, use_regex, case_sensitive),
                max_bytes,
            ));
        }

        if omitted > 0 {
            let omitted_str = if omitted >= OMITTED_COUNT_CAP {
                format!("{OMITTED_COUNT_CAP}+")
            } else {
                omitted.to_string()
            };
            results.push(format!(
                "... (truncated at {max_results} results; {omitted_str} more omitted)"
            ));
        }

        return Ok(enforce_output_limit(results.join("\n"), max_bytes));
    }

    // Glob-only mode.
    if files.is_empty() {
        return Ok(enforce_output_limit(
            format!(
                "No files matched glob '{}' in {}",
                glob.unwrap_or("*"),
                guard.display_rel(&start_path)
            ),
            max_bytes,
        ));
    }

    let total = files.len();
    let mut lines: Vec<String> = files
        .into_iter()
        .take(max_results)
        .map(|(_, rel)| rel)
        .collect();

    if total > max_results {
        lines.push(format!(
            "... (truncated at {max_results} results; {} more omitted)",
            total - max_results
        ));
    }

    Ok(enforce_output_limit(lines.join("\n"), max_bytes))
}

fn collect_files(
    guard: &WorkspaceGuard,
    start_root: &Path,
    dir: &Path,
    matcher: &IgnoreMatcher,
    glob: Option<&str>,
    out: &mut Vec<(std::path::PathBuf, String)>,
) -> anyhow::Result<()> {
    let read_dir =
        std::fs::read_dir(dir).with_context(|| format!("failed to read dir {}", dir.display()))?;

    let mut entries: Vec<(String, std::path::PathBuf, bool)> = Vec::new();
    for entry_res in read_dir {
        let entry =
            entry_res.with_context(|| format!("error reading entry in {}", dir.display()))?;
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let is_dir = ft.is_dir();
        if !is_dir && !ft.is_file() {
            continue;
        }
        let path = entry.path();
        // Never collect or descend into the account store, telegram state, or secret paths
        // (symlinks are skipped above; secret deny-list applies even when respect_ignore=false).
        if crate::paths::is_account_path(&path)
            || crate::paths::is_telegram_path(&path)
            || guard.is_secret_path(&path)
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel_for_ignore = path
            .strip_prefix(guard.root())
            .unwrap_or_else(|_| Path::new(&name));
        if matcher.is_ignored(rel_for_ignore, is_dir) {
            continue;
        }
        entries.push((name, path, is_dir));
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path, is_dir) in entries {
        if is_dir {
            collect_files(guard, start_root, &path, matcher, glob, out)?;
        } else {
            let rel_ws = guard.display_rel(&path).replace('\\', "/");
            let rel_start = path
                .strip_prefix(start_root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"));
            if glob.is_none_or(|g| matches_glob(g, &rel_ws, rel_start.as_deref(), &name)) {
                out.push((path, rel_ws));
            }
        }
    }

    Ok(())
}

fn matches_glob(glob: &str, rel_ws: &str, rel_start: Option<&str>, file_name: &str) -> bool {
    if glob.contains('/') {
        let pat = glob.trim_start_matches('/');
        glob_match(pat, rel_ws)
            || (!glob.starts_with('/') && rel_start.is_some_and(|r| glob_match(pat, r)))
    } else {
        glob_match(glob, file_name)
    }
}

fn is_binary_prefix(file: &mut File) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut buf = [0u8; BINARY_CHECK_BYTES];
    let n = file.read(&mut buf)?;
    let is_bin = buf[..n].contains(&0u8);
    file.seek(SeekFrom::Start(0))?;
    Ok(is_bin)
}

fn line_matches(
    line: &str,
    query: &str,
    case_sensitive: bool,
    query_lower: Option<&str>,
    regex: Option<&MiniRegex>,
) -> bool {
    if let Some(re) = regex {
        return re.is_match(line);
    }
    if case_sensitive {
        line.contains(query)
    } else if query.is_ascii() {
        ascii_contains_ignore_case(line.as_bytes(), query.as_bytes())
    } else {
        line.to_lowercase()
            .contains(query_lower.unwrap_or_default())
    }
}

fn ascii_contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|win| win.eq_ignore_ascii_case(needle))
}

fn format_no_match_message(q: &str, use_regex: bool, case_sensitive: bool) -> String {
    let mut out = if use_regex {
        format!("No matches found for regex `{q}`")
    } else {
        format!("No matches found for substring query `{q}`")
    };
    if case_sensitive {
        out.push_str(" (case_sensitive=true)");
    }
    if !use_regex && looks_like_regex(q) {
        out.push_str(" (plain substring search; set regex=true for regular expressions)");
    }
    out.push('.');
    out
}

fn looks_like_regex(q: &str) -> bool {
    q.chars().any(|c| {
        matches!(
            c,
            '^' | '$' | '|' | '\\' | '[' | '(' | '*' | '+' | '?' | '.'
        )
    })
}

fn enforce_output_limit(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = text.len() - end;
    text.truncate(end);
    text.push_str(&format!(
        "\n... (output truncated at {max_bytes} bytes; {omitted} bytes omitted)"
    ));
    text
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => {
            let omitted = s[idx..].chars().count();
            format!("{}... (+{omitted} chars)", &s[..idx])
        }
        None => s.to_string(),
    }
}

const UNPATCHED: usize = usize::MAX;

#[derive(Debug, Clone)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Whitespace(bool),
    Digit(bool),
    Word(bool),
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Any,
    Literal(char),
    Whitespace(bool),
    Digit(bool),
    Word(bool),
    Class {
        items: Vec<ClassItem>,
        negated: bool,
    },
}

impl CharMatcher {
    fn matches(&self, ch: char, case_sensitive: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(c) => chars_equal(ch, *c, case_sensitive),
            Self::Whitespace(neg) => ch.is_whitespace() ^ neg,
            Self::Digit(neg) => ch.is_ascii_digit() ^ neg,
            Self::Word(neg) => is_word_char(ch) ^ neg,
            Self::Class { items, negated } => {
                let hit = items.iter().any(|item| match item {
                    ClassItem::Char(c) => chars_equal(ch, *c, case_sensitive),
                    ClassItem::Range(lo, hi) => char_in_range(ch, *lo, *hi, case_sensitive),
                    ClassItem::Whitespace(neg) => ch.is_whitespace() ^ neg,
                    ClassItem::Digit(neg) => ch.is_ascii_digit() ^ neg,
                    ClassItem::Word(neg) => is_word_char(ch) ^ neg,
                });
                hit ^ negated
            }
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn chars_equal(a: char, b: char, case_sensitive: bool) -> bool {
    if case_sensitive || a == b {
        return a == b;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(&b);
    }
    a.to_lowercase().eq(b.to_lowercase())
}

fn char_in_range(ch: char, lo: char, hi: char, case_sensitive: bool) -> bool {
    if lo <= ch && ch <= hi {
        return true;
    }
    if case_sensitive {
        return false;
    }
    if ch.is_ascii() {
        let lower = ch.to_ascii_lowercase();
        let upper = ch.to_ascii_uppercase();
        return (lo <= lower && lower <= hi) || (lo <= upper && upper <= hi);
    }
    ch.to_lowercase().any(|c| lo <= c && c <= hi) || ch.to_uppercase().any(|c| lo <= c && c <= hi)
}

#[derive(Debug, Clone)]
enum State {
    Char(CharMatcher, usize),
    Split(usize, usize),
    AnchorStart(usize),
    AnchorEnd(usize),
    WordBoundary(usize),
    Empty(usize),
    Match,
}

#[derive(Debug, Clone, Copy)]
enum Patch {
    Out(usize),
    SplitFirst(usize),
    SplitSecond(usize),
}

struct Frag {
    start: usize,
    outs: Vec<Patch>,
}

/// Pure-Rust Thompson NFA regular expression matcher.
#[derive(Debug, Clone)]
pub struct MiniRegex {
    states: Vec<State>,
    start: usize,
    case_sensitive: bool,
}

impl MiniRegex {
    pub fn compile(pattern: &str, case_sensitive: bool) -> anyhow::Result<Self> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut compiler = RegexCompiler {
            chars: &chars,
            pos: 0,
            states: Vec::new(),
        };
        let root = compiler.parse_alt(false)?;
        if compiler.pos < compiler.chars.len() {
            bail!(
                "unexpected '{}' in regex at position {}",
                compiler.chars[compiler.pos],
                compiler.pos
            );
        }
        let match_state = compiler.push_state(State::Match);
        compiler.patch(&root.outs, match_state);
        Ok(Self {
            states: compiler.states,
            start: root.start,
            case_sensitive,
        })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut curr: Vec<usize> = Vec::new();
        let mut next: Vec<usize> = Vec::new();
        let mut visited = vec![0usize; self.states.len()];
        let mut generation = 1usize;

        self.add_state(self.start, 0, &chars, &mut curr, &mut visited, generation);
        if curr.iter().any(|&s| matches!(self.states[s], State::Match)) {
            return true;
        }

        for i in 0..chars.len() {
            let ch = chars[i];
            next.clear();
            generation += 1;
            for &s in &curr {
                if let State::Char(ref matcher, target) = self.states[s]
                    && matcher.matches(ch, self.case_sensitive)
                {
                    self.add_state(target, i + 1, &chars, &mut next, &mut visited, generation);
                }
            }
            std::mem::swap(&mut curr, &mut next);
            // Allow unanchored matches to start at position i + 1.
            self.add_state(
                self.start,
                i + 1,
                &chars,
                &mut curr,
                &mut visited,
                generation,
            );
            if curr.iter().any(|&s| matches!(self.states[s], State::Match)) {
                return true;
            }
        }

        false
    }

    fn add_state(
        &self,
        state: usize,
        pos: usize,
        chars: &[char],
        list: &mut Vec<usize>,
        visited: &mut [usize],
        generation: usize,
    ) {
        if state == UNPATCHED || visited[state] == generation {
            return;
        }
        visited[state] = generation;
        match self.states[state] {
            State::Split(a, b) => {
                self.add_state(a, pos, chars, list, visited, generation);
                self.add_state(b, pos, chars, list, visited, generation);
            }
            State::AnchorStart(target) => {
                if pos == 0 {
                    self.add_state(target, pos, chars, list, visited, generation);
                }
            }
            State::AnchorEnd(target) => {
                if pos == chars.len() {
                    self.add_state(target, pos, chars, list, visited, generation);
                }
            }
            State::WordBoundary(target) => {
                let prev_w = pos > 0 && is_word_char(chars[pos - 1]);
                let curr_w = pos < chars.len() && is_word_char(chars[pos]);
                if prev_w != curr_w {
                    self.add_state(target, pos, chars, list, visited, generation);
                }
            }
            State::Empty(target) => {
                self.add_state(target, pos, chars, list, visited, generation);
            }
            State::Char(_, _) | State::Match => list.push(state),
        }
    }
}

struct RegexCompiler<'a> {
    chars: &'a [char],
    pos: usize,
    states: Vec<State>,
}

impl<'a> RegexCompiler<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn push_state(&mut self, state: State) -> usize {
        let idx = self.states.len();
        self.states.push(state);
        idx
    }

    fn empty_frag(&mut self) -> Frag {
        let s = self.push_state(State::Empty(UNPATCHED));
        Frag {
            start: s,
            outs: vec![Patch::Out(s)],
        }
    }

    fn patch(&mut self, patches: &[Patch], target: usize) {
        for &p in patches {
            match p {
                Patch::Out(idx) => match &mut self.states[idx] {
                    State::Char(_, next)
                    | State::AnchorStart(next)
                    | State::AnchorEnd(next)
                    | State::WordBoundary(next)
                    | State::Empty(next) => *next = target,
                    _ => {}
                },
                Patch::SplitFirst(idx) => {
                    if let State::Split(a, _) = &mut self.states[idx] {
                        *a = target;
                    }
                }
                Patch::SplitSecond(idx) => {
                    if let State::Split(_, b) = &mut self.states[idx] {
                        *b = target;
                    }
                }
            }
        }
    }

    fn parse_alt(&mut self, in_group: bool) -> anyhow::Result<Frag> {
        let mut left = self.parse_concat(in_group)?;
        while self.peek() == Some('|') {
            self.next_char();
            let right = self.parse_concat(in_group)?;
            let split = self.push_state(State::Split(left.start, right.start));
            let mut outs = left.outs;
            outs.extend(right.outs);
            left = Frag { start: split, outs };
        }
        Ok(left)
    }

    fn parse_concat(&mut self, in_group: bool) -> anyhow::Result<Frag> {
        let mut frag: Option<Frag> = None;
        while let Some(ch) = self.peek() {
            if ch == '|' {
                break;
            }
            if ch == ')' {
                if in_group {
                    break;
                }
                bail!("unmatched ')' in regex at position {}", self.pos);
            }
            let atom = self.parse_quantified()?;
            frag = Some(match frag {
                None => atom,
                Some(prev) => {
                    self.patch(&prev.outs, atom.start);
                    Frag {
                        start: prev.start,
                        outs: atom.outs,
                    }
                }
            });
        }
        Ok(frag.unwrap_or_else(|| self.empty_frag()))
    }

    fn parse_quantified(&mut self) -> anyhow::Result<Frag> {
        let mut atom = self.parse_atom()?;
        while let Some(q) = self.peek() {
            if !matches!(q, '*' | '+' | '?') {
                break;
            }
            self.next_char();
            let lazy = if self.peek() == Some('?') {
                self.next_char();
                true
            } else {
                false
            };
            if let Some(extra @ ('*' | '+' | '?')) = self.peek() {
                bail!(
                    "unexpected quantifier '{extra}' in regex at position {}",
                    self.pos
                );
            }
            atom = match q {
                '?' => {
                    let s = if lazy {
                        self.push_state(State::Split(UNPATCHED, atom.start))
                    } else {
                        self.push_state(State::Split(atom.start, UNPATCHED))
                    };
                    let skip = if lazy {
                        Patch::SplitFirst(s)
                    } else {
                        Patch::SplitSecond(s)
                    };
                    let mut outs = atom.outs;
                    outs.push(skip);
                    Frag { start: s, outs }
                }
                '*' => {
                    let s = if lazy {
                        self.push_state(State::Split(UNPATCHED, atom.start))
                    } else {
                        self.push_state(State::Split(atom.start, UNPATCHED))
                    };
                    self.patch(&atom.outs, s);
                    let exit = if lazy {
                        Patch::SplitFirst(s)
                    } else {
                        Patch::SplitSecond(s)
                    };
                    Frag {
                        start: s,
                        outs: vec![exit],
                    }
                }
                '+' => {
                    let s = if lazy {
                        self.push_state(State::Split(UNPATCHED, atom.start))
                    } else {
                        self.push_state(State::Split(atom.start, UNPATCHED))
                    };
                    self.patch(&atom.outs, s);
                    let exit = if lazy {
                        Patch::SplitFirst(s)
                    } else {
                        Patch::SplitSecond(s)
                    };
                    Frag {
                        start: atom.start,
                        outs: vec![exit],
                    }
                }
                _ => unreachable!(),
            };
        }
        Ok(atom)
    }

    fn parse_atom(&mut self) -> anyhow::Result<Frag> {
        let Some(ch) = self.next_char() else {
            bail!("unexpected end of regex");
        };
        match ch {
            '(' => {
                if self.chars.get(self.pos..self.pos + 2) == Some(&['?', ':']) {
                    self.pos += 2;
                }
                let inner = self.parse_alt(true)?;
                if self.next_char() != Some(')') {
                    bail!("unclosed '(' in regex");
                }
                Ok(inner)
            }
            '[' => {
                let matcher = self.parse_char_class()?;
                let s = self.push_state(State::Char(matcher, UNPATCHED));
                Ok(Frag {
                    start: s,
                    outs: vec![Patch::Out(s)],
                })
            }
            '^' => {
                let s = self.push_state(State::AnchorStart(UNPATCHED));
                Ok(Frag {
                    start: s,
                    outs: vec![Patch::Out(s)],
                })
            }
            '$' => {
                let s = self.push_state(State::AnchorEnd(UNPATCHED));
                Ok(Frag {
                    start: s,
                    outs: vec![Patch::Out(s)],
                })
            }
            '.' => {
                let s = self.push_state(State::Char(CharMatcher::Any, UNPATCHED));
                Ok(Frag {
                    start: s,
                    outs: vec![Patch::Out(s)],
                })
            }
            '\\' => self.parse_escape(),
            '*' | '+' | '?' => {
                bail!(
                    "quantifier '{ch}' has nothing to repeat at position {}",
                    self.pos - 1
                );
            }
            other => {
                let s = self.push_state(State::Char(CharMatcher::Literal(other), UNPATCHED));
                Ok(Frag {
                    start: s,
                    outs: vec![Patch::Out(s)],
                })
            }
        }
    }

    fn parse_escape(&mut self) -> anyhow::Result<Frag> {
        let Some(esc) = self.next_char() else {
            bail!("trailing '\\' in regex");
        };
        if esc == 'b' {
            let s = self.push_state(State::WordBoundary(UNPATCHED));
            return Ok(Frag {
                start: s,
                outs: vec![Patch::Out(s)],
            });
        }
        let matcher = match esc {
            's' => CharMatcher::Whitespace(false),
            'S' => CharMatcher::Whitespace(true),
            'd' => CharMatcher::Digit(false),
            'D' => CharMatcher::Digit(true),
            'w' => CharMatcher::Word(false),
            'W' => CharMatcher::Word(true),
            't' => CharMatcher::Literal('\t'),
            'n' => CharMatcher::Literal('\n'),
            'r' => CharMatcher::Literal('\r'),
            other => CharMatcher::Literal(other),
        };
        let s = self.push_state(State::Char(matcher, UNPATCHED));
        Ok(Frag {
            start: s,
            outs: vec![Patch::Out(s)],
        })
    }

    fn parse_char_class(&mut self) -> anyhow::Result<CharMatcher> {
        let negated = if self.peek() == Some('^') {
            self.next_char();
            true
        } else {
            false
        };

        let mut items: Vec<ClassItem> = Vec::new();
        let mut closed = false;
        while let Some(ch) = self.next_char() {
            if ch == ']' {
                closed = true;
                break;
            }
            let first = self.parse_class_atom(ch)?;
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']') {
                let ClassItem::Char(start_c) = first else {
                    bail!("invalid character class range in regex");
                };
                self.next_char(); // consume '-'
                let Some(raw_end) = self.next_char() else {
                    bail!("unclosed '[' in regex");
                };
                let ClassItem::Char(end_c) = self.parse_class_atom(raw_end)? else {
                    bail!("invalid character class range endpoint in regex");
                };
                if start_c > end_c {
                    bail!("invalid character range '{start_c}-{end_c}' in regex");
                }
                items.push(ClassItem::Range(start_c, end_c));
            } else {
                items.push(first);
            }
        }

        if !closed {
            bail!("unclosed '[' in regex");
        }
        if items.is_empty() {
            bail!("empty character class '[]' in regex");
        }

        Ok(CharMatcher::Class { items, negated })
    }

    fn parse_class_atom(&mut self, ch: char) -> anyhow::Result<ClassItem> {
        if ch != '\\' {
            return Ok(ClassItem::Char(ch));
        }
        let Some(esc) = self.next_char() else {
            bail!("unclosed '[' in regex (trailing '\\')");
        };
        Ok(match esc {
            's' => ClassItem::Whitespace(false),
            'S' => ClassItem::Whitespace(true),
            'd' => ClassItem::Digit(false),
            'D' => ClassItem::Digit(true),
            'w' => ClassItem::Word(false),
            'W' => ClassItem::Word(true),
            't' => ClassItem::Char('\t'),
            'n' => ClassItem::Char('\n'),
            'r' => ClassItem::Char('\r'),
            other => ClassItem::Char(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_glob_and_grep_modes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "*.ignored\n").unwrap();

        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"Hello World\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/nested/lib.rs"),
            "pub fn helper() {}\n// hello\n",
        )
        .unwrap();
        std::fs::write(root.join("README.md"), "Hello docs\n").unwrap();
        std::fs::write(root.join("target/debug/out.rs"), "hello ignored target\n").unwrap();
        std::fs::write(root.join(".git/config"), "hello ignored git\n").unwrap();
        std::fs::write(root.join("skip.ignored"), "hello ignored gitignore\n").unwrap();
        std::fs::write(root.join("bin.dat"), b"hello\0binary").unwrap();

        let guard = WorkspaceGuard::new(root.to_path_buf(), false).unwrap();

        // Both empty -> error
        assert!(run_search(&guard, SearchArgs::default()).is_err());

        // Glob-only mode
        let glob_rs = run_search(
            &guard,
            SearchArgs {
                glob: Some("*.rs".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(glob_rs, "src/main.rs\nsrc/nested/lib.rs");

        // Subdir + ** glob
        let glob_nested = run_search(
            &guard,
            SearchArgs {
                glob: Some("src/**/*.rs".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(glob_nested, "src/main.rs\nsrc/nested/lib.rs");

        // Case-insensitive grep (skips .git, target, .gitignore, binary)
        let grep_ci = run_search(
            &guard,
            SearchArgs {
                query: Some("hello".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(grep_ci.contains("README.md:1: Hello docs"));
        assert!(grep_ci.contains("src/main.rs:2:"));
        assert!(grep_ci.contains("src/nested/lib.rs:2: // hello"));
        assert!(!grep_ci.contains("target/"));
        assert!(!grep_ci.contains(".git/"));
        assert!(!grep_ci.contains("skip.ignored"));
        assert!(!grep_ci.contains("bin.dat"));

        // Case-sensitive grep
        let grep_cs = run_search(
            &guard,
            SearchArgs {
                query: Some("Hello".into()),
                case_sensitive: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(grep_cs.contains("README.md:1:"));
        assert!(grep_cs.contains("src/main.rs:2:"));
        assert!(!grep_cs.contains("src/nested/lib.rs"));

        // Truncation reports omitted count
        let grep_cap = run_search(
            &guard,
            SearchArgs {
                query: Some("hello".into()),
                max_results: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(grep_cap.contains("truncated at 1 results; 2 more omitted"));

        // Line truncation at 200 chars
        let long_line = format!("needle {}", "x".repeat(250));
        std::fs::write(root.join("long.txt"), long_line).unwrap();
        let long_out = run_search(
            &guard,
            SearchArgs {
                query: Some("needle".into()),
                glob: Some("long.txt".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(long_out.ends_with("... (+57 chars)"));
        assert!(long_out.chars().count() < 230);
    }

    #[test]
    fn search_regex_context_files_only_and_hints() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    let x = foo42;\n    let y = 1;\n    let z = 2;\n    let w = bar7;\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn helper() {}\n// pub fn commented() {}\nfn foo_only() { foo1; }\n",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(root.to_path_buf(), false).unwrap();

        // Substring no-match hint
        let no_match_sub = run_search(
            &guard,
            SearchArgs {
                query: Some(r"fn\s+main".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            no_match_sub,
            "No matches found for substring query `fn\\s+main` (plain substring search; set regex=true for regular expressions)."
        );

        // Regex fn\s+main
        let re_main = run_search(
            &guard,
            SearchArgs {
                query: Some(r"fn\s+main".into()),
                regex: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(re_main, "src/main.rs:1: fn main() {");

        // Regex alternation + group + \d+
        let re_alt = run_search(
            &guard,
            SearchArgs {
                query: Some(r"(foo|bar)\d+".into()),
                regex: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(re_alt.contains("src/lib.rs:3:"));
        assert!(re_alt.contains("src/main.rs:2:"));
        assert!(re_alt.contains("src/main.rs:5:"));

        // Regex anchor ^pub\s+fn
        let re_pub = run_search(
            &guard,
            SearchArgs {
                query: Some(r"^pub\s+fn".into()),
                regex: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(re_pub, "src/lib.rs:1: pub fn helper() {}");

        // Regex no-match message
        let no_match_re = run_search(
            &guard,
            SearchArgs {
                query: Some(r"^zzz\d+$".into()),
                regex: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(no_match_re, "No matches found for regex `^zzz\\d+$`.");

        // Malformed regex syntax errors
        for bad in ["[unclosed", "(unclosed", "*leading", "a)b"] {
            assert!(
                run_search(
                    &guard,
                    SearchArgs {
                        query: Some(bad.into()),
                        regex: Some(true),
                        ..Default::default()
                    },
                )
                .is_err(),
                "expected syntax error for {bad}"
            );
        }

        // Direct MiniRegex checks: lazy quantifier, negated class, word boundary, case insensitivity
        let lazy = MiniRegex::compile(r"a.*?b", true).unwrap();
        assert!(lazy.is_match("xxaxxbxx"));
        let neg_class = MiniRegex::compile(r"^[^0-9]+$", true).unwrap();
        assert!(neg_class.is_match("abc"));
        assert!(!neg_class.is_match("ab3c"));
        let wb = MiniRegex::compile(r"\bfoo\b", false).unwrap();
        assert!(wb.is_match("bar FOO baz"));
        assert!(!wb.is_match("foobar"));

        // files_only mode
        let files = run_search(
            &guard,
            SearchArgs {
                query: Some(r"(foo|bar)\d+".into()),
                regex: Some(true),
                files_only: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(files, "src/lib.rs (1 match)\nsrc/main.rs (2 matches)");

        let files_capped = run_search(
            &guard,
            SearchArgs {
                query: Some(r"(foo|bar)\d+".into()),
                regex: Some(true),
                files_only: Some(true),
                max_results: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(files_capped.contains("src/lib.rs (1 match)"));
        assert!(files_capped.contains("truncated at 1 results; 1 more omitted"));

        // context_lines mode: adjacent hunks merge cleanly without '--'
        let ctx = run_search(
            &guard,
            SearchArgs {
                query: Some(r"(foo|bar)\d+".into()),
                regex: Some(true),
                glob: Some("main.rs".into()),
                context_lines: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            ctx,
            [
                "src/main.rs-1- fn main() {",
                "src/main.rs:2:     let x = foo42;",
                "src/main.rs-3-     let y = 1;",
                "src/main.rs-4-     let z = 2;",
                "src/main.rs:5:     let w = bar7;",
                "src/main.rs-6- }",
            ]
            .join("\n")
        );

        // Non-adjacent hunks are separated by '--'
        std::fs::write(
            root.join("src/gap.rs"),
            "line1\nfoo1\nline3\nline4\nline5\nbar2\nline7\n",
        )
        .unwrap();
        let ctx_gap = run_search(
            &guard,
            SearchArgs {
                query: Some(r"(foo|bar)\d+".into()),
                regex: Some(true),
                glob: Some("gap.rs".into()),
                context_lines: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            ctx_gap,
            [
                "src/gap.rs-1- line1",
                "src/gap.rs:2: foo1",
                "src/gap.rs-3- line3",
                "--",
                "src/gap.rs-5- line5",
                "src/gap.rs:6: bar2",
                "src/gap.rs-7- line7",
            ]
            .join("\n")
        );
    }

    #[test]
    fn search_context_truncation_never_mislabels_matching_lines_and_smart_no_match_hints() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("ctx.txt"),
            "match one\nmatch two\nmatch three\nplain four\nplain five\n",
        )
        .unwrap();
        std::fs::write(root.join("trunc.txt"), format!("hit {}", "z".repeat(220))).unwrap();

        let guard = WorkspaceGuard::new(root.to_path_buf(), false).unwrap();

        // R1: max_results=2, context_lines=2 includes line 3 in hunk; line 3 also matches and must use ':' not '-'.
        let ctx_truncated = run_search(
            &guard,
            SearchArgs {
                query: Some("match".into()),
                glob: Some("ctx.txt".into()),
                context_lines: Some(2),
                max_results: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ctx_truncated.contains("ctx.txt:1: match one"));
        assert!(ctx_truncated.contains("ctx.txt:2: match two"));
        assert!(ctx_truncated.contains("ctx.txt:3: match three"));
        assert!(!ctx_truncated.contains("ctx.txt-3-"));
        assert!(ctx_truncated.contains("ctx.txt-4- plain four"));
        assert!(ctx_truncated.contains("... (truncated at 2 results; 1 more omitted)"));

        // R5: truncation suffix reports (+N chars)
        let trunc_out = run_search(
            &guard,
            SearchArgs {
                query: Some("hit".into()),
                glob: Some("trunc.txt".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(trunc_out.ends_with("... (+24 chars)"));

        // R6: plain substring query without regex metacharacters omits regex hint
        let plain_no_match = run_search(
            &guard,
            SearchArgs {
                query: Some("absent_word".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            plain_no_match,
            "No matches found for substring query `absent_word`."
        );

        // R6: case_sensitive=true is mentioned on no-match (both plain and regex-like)
        let cs_plain = run_search(
            &guard,
            SearchArgs {
                query: Some("MATCH".into()),
                case_sensitive: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            cs_plain,
            "No matches found for substring query `MATCH` (case_sensitive=true)."
        );

        let cs_regex_like = run_search(
            &guard,
            SearchArgs {
                query: Some("MATCH.*".into()),
                case_sensitive: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            cs_regex_like,
            "No matches found for substring query `MATCH.*` (case_sensitive=true) (plain substring search; set regex=true for regular expressions)."
        );

        let cs_regex = run_search(
            &guard,
            SearchArgs {
                query: Some("^MATCH$".into()),
                regex: Some(true),
                case_sensitive: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            cs_regex,
            "No matches found for regex `^MATCH$` (case_sensitive=true)."
        );
    }
}
