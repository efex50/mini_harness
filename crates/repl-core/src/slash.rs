//! The slash-command registry driving parsing, help, completion and the frontend catalog.

use crate::api::{BusyPolicy, Catalog, CommandInfo};

/// What a command's arguments complete to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    None,
    Backend,
    /// Model, then reasoning level.
    Model,
    Mode,
    Session,
    Role,
    /// Workspace path; completing it needs I/O, so the driver does it.
    Path,
    /// A fixed set of first arguments as `(value, description)`.
    Words(&'static [(&'static str, &'static str)]),
    Free,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashSpec {
    /// Canonical name including the slash.
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub help: &'static str,
    pub busy: BusyPolicy,
    pub args: ArgKind,
}

impl SlashSpec {
    pub fn takes_arg(&self) -> bool {
        self.args != ArgKind::None
    }

    pub fn info(&self) -> CommandInfo {
        CommandInfo {
            name: self.name.to_string(),
            aliases: self.aliases.iter().map(ToString::to_string).collect(),
            help: self.help.to_string(),
            busy_policy: self.busy,
            takes_arg: self.takes_arg(),
        }
    }
}

const fn spec(
    name: &'static str,
    aliases: &'static [&'static str],
    usage: &'static str,
    help: &'static str,
    busy: BusyPolicy,
    args: ArgKind,
) -> SlashSpec {
    SlashSpec {
        name,
        aliases,
        usage,
        help,
        busy,
        args,
    }
}

const SETTINGS_WORDS: &[(&str, &str)] = &[
    ("show", "Show current settings & file path"),
    ("account-strategy", "Set account selection strategy"),
    ("compact", "Set compaction options (native|stale-ttl)"),
    ("rtk", "Toggle shell output condensation (on|off)"),
    ("thoughts", "Toggle thought display"),
    ("compact-model", "Set compaction model"),
    ("compact-reasoning", "Set compaction reasoning level"),
    ("advisor-model", "Set advisor model"),
    ("role", "Set subagent role model or candidate list"),
    ("subagent", "Set subagent options"),
    ("replay", "Set replay budgets"),
    ("reset", "Reset all settings to defaults"),
];
const PRIMER_WORDS: &[(&str, &str)] = &[
    ("refresh", "Regenerate the project primer"),
    ("show", "Show the project primer"),
    ("off", "Disable the primer"),
    ("on", "Enable the primer"),
];
const SKILLS_WORDS: &[(&str, &str)] = &[("read", "Display a skill's SKILL.md body")];
const WORKER_WORDS: &[(&str, &str)] = &[
    ("all", "Match all connected workers"),
    ("tag:", "Filter workers by tag"),
    ("os:", "Filter workers by OS"),
];
const DEBUG_WORDS: &[(&str, &str)] = &[
    ("level", "Set capture level: level <level> [target]"),
    ("console", "Live console threshold (warn|error|off)"),
    ("tail", "Show the newest records"),
    ("grep", "Search records"),
    ("clear", "Empty the log ring"),
    ("export", "Write the redacted ring to a file"),
];
const RECORD_WORDS: &[(&str, &str)] = &[("on", "Start recording"), ("off", "Stop recording")];
const NET_WORDS: &[(&str, &str)] = &[
    (
        "off",
        "Deny network access (web tools & network egress disabled)",
    ),
    (
        "ask",
        "Allow web_search/web_fetch; ask human for egress/browser",
    ),
    ("on", "Allow network access without asking"),
];

use ArgKind as A;
use BusyPolicy::{Immediate as Now, QueueUntilIdle as Queue, Reject};

#[rustfmt::skip]
pub const SLASH_COMMANDS: &[SlashSpec] = &[
    spec("/help", &[], "/help", "Show help", Now, A::None),
    spec("/backend", &[], "/backend [name] [--model <id>]", "Switch active backend", Reject, A::Backend),
    spec("/model", &[], "/model [model] [reasoning]", "List or switch model & reasoning", Reject, A::Model),
    spec("/mode", &[], "/mode <auto-read|plan|ask|auto-all>", "Switch permission mode", Now, A::Mode),
    spec("/net", &[], "/net [off|ask|on]", "Show or switch network policy", Now, A::Words(NET_WORDS)),
    spec("/session", &["/sessions", "/resume"], "/session [list|new|<id>]", "List, start, or resume sessions", Reject, A::Session),
    spec("/compact", &[], "/compact [focus...]", "Compact conversation into a new session", Queue, A::Free),
    spec("/settings", &["/config"], "/settings [show|...]", "Show or update harness settings", Now, A::Words(SETTINGS_WORDS)),
    spec("/role", &[], "/role <role> <backend> <model> [reasoning]", "Set subagent role model", Now, A::Role),
    spec("/subagent", &[], "/subagent <backend> [--model M] <task>", "Run a one-shot subagent", Queue, A::Backend),
    spec("/primer", &[], "/primer [refresh|show|off|on]", "Project primer shared by subagents", Queue, A::Words(PRIMER_WORDS)),
    spec("/skills", &[], "/skills [read <name>]", "List loaded skills or read one", Now, A::Words(SKILLS_WORDS)),
    spec("/workers", &[], "/workers [selector]", "List connected fleet workers", Now, A::Words(WORKER_WORDS)),
    spec("/fleet", &[], "/fleet [selector]", "List connected fleet workers (alias for /workers)", Now, A::Words(WORKER_WORDS)),
    spec("/ls", &[], "/ls [path]", "List workspace files locally", Now, A::Path),
    spec("/read", &[], "/read <path> [offset] [limit]", "Read a workspace file locally", Now, A::Path),
    spec("/shell", &[], "/shell [cmd]  or  !<cmd>", "Run a local shell command", Queue, A::Free),
    spec("/thoughts", &[], "/thoughts", "Toggle thought display", Now, A::None),
    spec("/history", &[], "/history [limit]", "List saved conversation sessions", Now, A::Free),
    spec("/status", &[], "/status", "Show session & policy status", Now, A::None),
    spec("/stats", &["/usage"], "/stats", "Show token usage & prompt-cache hit rate", Now, A::None),
    spec("/debug", &[], "/debug [level|console|tail|grep|...]", "Inspect and export diagnostics logs", Now, A::Words(DEBUG_WORDS)),
    spec("/open", &[], "/open <path>", "Open a workspace file", Now, A::Path),
    spec("/diff", &[], "/diff <path>", "Show the diff of a file", Now, A::Path),
    spec("/servers", &[], "/servers", "Toggle the servers panel", Now, A::None),
    spec("/recordings", &[], "/recordings", "Toggle the recordings panel", Now, A::None),
    spec("/replay", &[], "/replay [recording]", "Replay a recording", Now, A::Free),
    spec("/record", &[], "/record [on|off]", "Record this conversation", Now, A::Words(RECORD_WORDS)),
    spec("/clear", &[], "/clear", "Clear the screen", Now, A::None),
    spec("/exit", &[], "/exit", "Exit REPL", Now, A::None),
    spec("/quit", &[], "/quit", "Exit REPL", Now, A::None),
];

/// Looks a command up by canonical name or alias.
pub fn find_spec(name: &str) -> Option<&'static SlashSpec> {
    SLASH_COMMANDS
        .iter()
        .find(|s| s.name == name || s.aliases.contains(&name))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSlash {
    pub spec: &'static SlashSpec,
    pub args: String,
}

impl ParsedSlash {
    /// Canonical name without the slash.
    pub fn name(&self) -> &'static str {
        self.spec.name.trim_start_matches('/')
    }
}

/// Parses a known slash command or a `!cmd` shell shortcut. Returns `None` for anything else,
/// including unknown commands.
pub fn parse_slash(line: &str) -> Option<ParsedSlash> {
    let line = line.trim();
    if let Some(command) = line.strip_prefix('!') {
        let command = command.trim();
        return (!command.is_empty()).then(|| ParsedSlash {
            spec: find_spec("/shell").expect("/shell is registered"),
            args: command.to_string(),
        });
    }
    let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    Some(ParsedSlash {
        spec: find_spec(name)?,
        args: args.trim().to_string(),
    })
}

/// Help text generated from the registry.
pub fn help_text() -> String {
    let width = SLASH_COMMANDS
        .iter()
        .map(|s| s.usage.len())
        .max()
        .unwrap_or(0);
    let mut out = String::from("Commands:\n");
    for s in SLASH_COMMANDS {
        out.push_str(&format!("  {:width$}  {}\n", s.usage, s.help));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub insert: String,
    pub description: String,
    /// An argument can follow.
    pub takes_arg: bool,
}

/// Candidates replacing `line[start..end]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completion {
    pub start: usize,
    pub end: usize,
    pub items: Vec<CompletionItem>,
    /// Set when the driver must complete this path prefix from the filesystem.
    pub path_prefix: Option<String>,
}

pub trait CompletionProvider: Send + Sync {
    /// `cursor` is a byte offset into `line`.
    fn complete(&self, line: &str, cursor: usize, catalog: &Catalog) -> Completion;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SlashCompleter;

impl CompletionProvider for SlashCompleter {
    fn complete(&self, line: &str, cursor: usize, catalog: &Catalog) -> Completion {
        let mut end = cursor.min(line.len());
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let head = &line[..end];
        let start = head
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let token = &head[start..];
        let query = token.to_ascii_lowercase();
        let mut out = Completion {
            start,
            end,
            ..Completion::default()
        };
        let before: Vec<&str> = head[..start].split_whitespace().collect();

        let Some((&command, args)) = before.split_first() else {
            if token.starts_with('/') {
                out.items = SLASH_COMMANDS
                    .iter()
                    .filter(|s| s.name.starts_with(&query))
                    .map(|s| CompletionItem {
                        insert: s.name.to_string(),
                        description: s.help.to_string(),
                        takes_arg: s.takes_arg(),
                    })
                    .collect();
            }
            return out;
        };
        let Some(spec) = find_spec(command) else {
            return out;
        };

        let matching = |values: &[crate::api::CatalogItem]| -> Vec<CompletionItem> {
            values
                .iter()
                .filter(|v| {
                    v.id.to_ascii_lowercase().contains(&query)
                        || v.description.to_ascii_lowercase().contains(&query)
                })
                .map(|v| CompletionItem {
                    insert: v.id.clone(),
                    description: v.description.clone(),
                    takes_arg: false,
                })
                .collect()
        };
        let words = |values: &[(&str, &str)]| -> Vec<CompletionItem> {
            values
                .iter()
                .filter(|(word, _)| word.starts_with(&query))
                .map(|(word, description)| CompletionItem {
                    insert: word.to_string(),
                    description: description.to_string(),
                    takes_arg: false,
                })
                .collect()
        };

        match (spec.args, args.len()) {
            (ArgKind::Backend, 0) => out.items = matching(&catalog.backends),
            (ArgKind::Model, 0) => out.items = matching(&catalog.models),
            (ArgKind::Model, 1) => out.items = matching(&catalog.reasoning),
            (ArgKind::Mode, 0) => out.items = matching(&catalog.modes),
            (ArgKind::Session, 0) => {
                out.items = words(&[
                    ("new", "Start a fresh session"),
                    ("list", "List saved sessions"),
                ]);
                out.items.extend(matching(&catalog.sessions));
            }
            (ArgKind::Role, 0) => out.items = matching(&catalog.roles),
            (ArgKind::Role, 1) => out.items = matching(&catalog.backends),
            (ArgKind::Role, 2) => out.items = matching(&catalog.models),
            (ArgKind::Words(values), 0) => out.items = words(values),
            (ArgKind::Path, 0) => out.path_prefix = Some(token.to_string()),
            _ => {}
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CatalogItem;

    fn inserts(line: &str, catalog: &Catalog) -> Vec<String> {
        SlashCompleter
            .complete(line, line.len(), catalog)
            .items
            .into_iter()
            .map(|i| i.insert)
            .collect()
    }

    fn catalog() -> Catalog {
        Catalog {
            backends: vec![CatalogItem::new("agy", "Antigravity")],
            models: vec![
                CatalogItem::new("opus", "Opus"),
                CatalogItem::new("sonnet", "Sonnet"),
            ],
            reasoning: vec![CatalogItem::new("high", "High effort")],
            modes: vec![CatalogItem::new("plan", "Read-only")],
            sessions: vec![CatalogItem::new("sess-abc", "fix bug")],
            roles: vec![CatalogItem::new("coder", "Writes code")],
            ..Catalog::default()
        }
    }

    #[test]
    fn registry_names_are_unique_and_complete() {
        let mut seen = std::collections::HashSet::new();
        for s in SLASH_COMMANDS {
            for name in std::iter::once(&s.name).chain(s.aliases) {
                assert!(seen.insert(*name), "duplicate {name}");
            }
            assert!(help_text().contains(s.usage));
        }
        for name in
            "help backend model mode net session compact settings role subagent primer skills workers \
                     fleet ls read shell thoughts history status stats debug open diff servers \
                     recordings replay record clear exit quit"
                .split_whitespace()
        {
            assert!(find_spec(&format!("/{name}")).is_some(), "missing /{name}");
        }
    }

    #[test]
    fn parses_commands_aliases_and_shell_shortcut() {
        let parsed = parse_slash("  /model   sonnet high ").unwrap();
        assert_eq!(
            (parsed.name(), parsed.args.as_str()),
            ("model", "sonnet high")
        );
        assert_eq!(parse_slash("/resume 3").unwrap().name(), "session");
        assert_eq!(parse_slash("/config").unwrap().name(), "settings");
        let shell = parse_slash("!cargo test").unwrap();
        assert_eq!((shell.name(), shell.args.as_str()), ("shell", "cargo test"));
        for none in ["hello", "/nope", "/modelx", "!", "", "/"] {
            assert_eq!(parse_slash(none), None, "{none:?}");
        }
        assert_eq!(
            parse_slash("/debug").unwrap().spec.busy,
            BusyPolicy::Immediate
        );
        assert_eq!(
            parse_slash("/session new").unwrap().spec.busy,
            BusyPolicy::Reject
        );
    }

    #[test]
    fn completes_commands_and_catalog_arguments() {
        let c = catalog();
        assert_eq!(inserts("/mo", &c), ["/model", "/mode"]);
        assert_eq!(inserts("/backend ", &c), ["agy"]);
        assert_eq!(inserts("/model so", &c), ["sonnet"]);
        assert_eq!(inserts("/model sonnet h", &c), ["high"]);
        assert_eq!(inserts("/mode ", &c), ["plan"]);
        assert_eq!(inserts("/net ", &c), ["off", "ask", "on"]);
        assert_eq!(inserts("/net a", &c), ["ask"]);
        assert_eq!(inserts("/resume ", &c), ["new", "list", "sess-abc"]);
        assert_eq!(inserts("/role ", &c), ["coder"]);
        assert_eq!(inserts("/debug c", &c), ["console", "clear"]);
        assert!(inserts("plain text", &c).is_empty());
        assert!(inserts("/nope ", &c).is_empty());
    }

    #[test]
    fn completion_range_path_prefix_and_cursor_clamping() {
        let c = catalog();
        let got = SlashCompleter.complete("/model so tail", 9, &c);
        assert_eq!((got.start, got.end), (7, 9));
        let got = SlashCompleter.complete("/open src/ma", 12, &c);
        assert_eq!(got.path_prefix.as_deref(), Some("src/ma"));
        // Cursor inside a multibyte character, and past the end.
        let got = SlashCompleter.complete("/read é", 7, &c);
        assert_eq!(got.end, 6);
        assert_eq!(SlashCompleter.complete("/he", 99, &c).items.len(), 1);
    }

    #[test]
    fn skills_command_parses_helps_and_completes() {
        let c = catalog();
        assert!(help_text().contains("/skills [read <name>]"));

        let list = parse_slash("/skills").unwrap();
        assert_eq!(
            (list.name(), list.args.as_str(), list.spec.busy),
            ("skills", "", BusyPolicy::Immediate)
        );
        let read = parse_slash("  /skills   read rust-errors ").unwrap();
        assert_eq!(
            (read.name(), read.args.as_str(), read.spec.busy),
            ("skills", "read rust-errors", BusyPolicy::Immediate)
        );

        assert_eq!(inserts("/sk", &c), ["/skills"]);
        assert_eq!(inserts("/skills ", &c), ["read"]);
        assert_eq!(inserts("/skills r", &c), ["read"]);
        assert!(inserts("/skills read ", &c).is_empty());
    }
}
