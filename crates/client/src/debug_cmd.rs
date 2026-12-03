//! The `/debug` slash command and the filtering behind live console warnings.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use harness_diag::{Diag, ExportFmt, LogLevel, LogQuery, LogRecord};

pub const USAGE: &str = "Usage: /debug [level <trace|debug|info|warn|error> [target] | \
console <warn|error|off> | tail [N] | grep <text> [--level L] [--target T] | clear | \
export [path] [--json]]";

const DEFAULT_TAIL: usize = 50;
const STATUS_RECORDS: usize = 20;
const GREP_LIMIT: usize = 200;
const RATE_PER_SEC: f64 = 10.0;
/// How long repeats and throttled lines are held before being summarized.
const FLUSH_AFTER: Duration = Duration::from_secs(1);

/// Least severe level printed live above the prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConsoleThreshold {
    #[default]
    Warn,
    Error,
    Off,
}

impl ConsoleThreshold {
    pub fn allows(self, level: LogLevel) -> bool {
        match self {
            Self::Warn => level <= LogLevel::Warn,
            Self::Error => level == LogLevel::Error,
            Self::Off => false,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Off => "off",
        }
    }
}

/// A line ready for the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    pub level: LogLevel,
    pub text: String,
}

struct Run {
    line: ConsoleLine,
    total: u64,
    reported: u64,
    deadline: Option<Instant>,
}

/// Collapses consecutive identical records and limits output to 10 lines per second.
///
/// Time is passed in so the behaviour is deterministic under test.
pub struct ConsoleLogFilter {
    run: Option<Run>,
    tokens: f64,
    refilled: Option<Instant>,
    throttled: u64,
    throttled_deadline: Option<Instant>,
    suppressed_total: u64,
}

impl Default for ConsoleLogFilter {
    fn default() -> Self {
        Self {
            run: None,
            tokens: RATE_PER_SEC,
            refilled: None,
            throttled: 0,
            throttled_deadline: None,
            suppressed_total: 0,
        }
    }
}

impl ConsoleLogFilter {
    /// Records throttled since creation.
    pub fn suppressed_total(&self) -> u64 {
        self.suppressed_total
    }

    pub fn push(&mut self, line: ConsoleLine, now: Instant) -> Vec<ConsoleLine> {
        let mut out = Vec::new();
        if let Some(run) = self.run.as_mut()
            && run.line == line
        {
            run.total += 1;
            run.deadline.get_or_insert(now + FLUSH_AFTER);
            return out;
        }
        self.flush_run(now, &mut out);
        self.run = Some(Run {
            line: line.clone(),
            total: 1,
            reported: 1,
            deadline: None,
        });
        self.emit(line, now, &mut out);
        out
    }

    /// When [`Self::flush_due`] next has something to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        let run = self.run.as_ref().and_then(|r| r.deadline);
        run.into_iter().chain(self.throttled_deadline).min()
    }

    pub fn flush_due(&mut self, now: Instant) -> Vec<ConsoleLine> {
        let mut out = Vec::new();
        if self
            .run
            .as_ref()
            .and_then(|r| r.deadline)
            .is_some_and(|d| d <= now)
        {
            self.flush_run(now, &mut out);
        }
        if self.throttled_deadline.is_some_and(|d| d <= now) {
            self.flush_throttled(&mut out);
        }
        out
    }

    /// Emits everything still held back.
    pub fn flush_all(&mut self, now: Instant) -> Vec<ConsoleLine> {
        let mut out = Vec::new();
        self.flush_run(now, &mut out);
        self.flush_throttled(&mut out);
        out
    }

    fn flush_run(&mut self, now: Instant, out: &mut Vec<ConsoleLine>) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        run.deadline = None;
        if run.total == run.reported {
            return;
        }
        run.reported = run.total;
        let line = ConsoleLine {
            level: run.line.level,
            text: format!("{} (×{})", run.line.text, run.total),
        };
        self.emit(line, now, out);
    }

    fn emit(&mut self, line: ConsoleLine, now: Instant, out: &mut Vec<ConsoleLine>) {
        if let Some(last) = self.refilled {
            let elapsed = now.saturating_duration_since(last).as_secs_f64();
            self.tokens = (self.tokens + elapsed * RATE_PER_SEC).min(RATE_PER_SEC);
        }
        self.refilled = Some(now);
        if self.tokens >= 1.0 {
            self.flush_throttled(out);
            self.tokens -= 1.0;
            out.push(line);
        } else {
            self.throttled += 1;
            self.suppressed_total += 1;
            self.throttled_deadline.get_or_insert(now + FLUSH_AFTER);
        }
    }

    fn flush_throttled(&mut self, out: &mut Vec<ConsoleLine>) {
        self.throttled_deadline = None;
        let count = std::mem::take(&mut self.throttled);
        if count > 0 {
            out.push(ConsoleLine {
                level: LogLevel::Warn,
                text: format!("⚠ {count} more warnings — /debug tail"),
            });
        }
    }
}

/// Console form of a record: no timestamp, so identical events compare equal.
pub fn console_line(record: &LogRecord) -> ConsoleLine {
    let mut text = format!(
        "{} {}: {}",
        record.level.as_str(),
        record.target,
        record.message
    );
    for (key, value) in &record.fields {
        let _ = write!(text, " {key}={value}");
    }
    ConsoleLine {
        level: record.level,
        text,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugCommand {
    Status,
    Level {
        level: String,
        target: Option<String>,
    },
    Console(ConsoleThreshold),
    Tail(usize),
    Grep {
        text: String,
        level: Option<LogLevel>,
        target: Option<String>,
    },
    Clear,
    Export {
        path: Option<String>,
        json: bool,
    },
}

fn parse_level(raw: &str) -> anyhow::Result<LogLevel> {
    Ok(match raw.to_ascii_lowercase().as_str() {
        "trace" => LogLevel::Trace,
        "debug" => LogLevel::Debug,
        "info" => LogLevel::Info,
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        _ => bail!("unknown level `{raw}` (use trace|debug|info|warn|error)"),
    })
}

impl DebugCommand {
    /// Parses the text following `/debug`.
    pub fn parse(rest: &str) -> anyhow::Result<Self> {
        let mut words = rest.split_whitespace();
        let Some(sub) = words.next() else {
            return Ok(Self::Status);
        };
        let args: Vec<&str> = words.collect();
        Ok(match (sub, args.as_slice()) {
            ("level", [level, target @ ..]) if target.len() <= 1 => {
                parse_level(level)?;
                Self::Level {
                    level: level.to_ascii_lowercase(),
                    target: target.first().map(ToString::to_string),
                }
            }
            ("console", ["warn"]) => Self::Console(ConsoleThreshold::Warn),
            ("console", ["error"]) => Self::Console(ConsoleThreshold::Error),
            ("console", ["off"]) => Self::Console(ConsoleThreshold::Off),
            ("tail", []) => Self::Tail(DEFAULT_TAIL),
            ("tail", [n]) => Self::Tail(
                n.parse()
                    .with_context(|| format!("invalid count `{n}`. {USAGE}"))?,
            ),
            ("grep", _) => parse_grep(&args)?,
            ("clear", []) => Self::Clear,
            ("export", _) => {
                let json = args.contains(&"--json");
                if let Some(flag) = args.iter().find(|a| a.starts_with("--") && **a != "--json") {
                    bail!("unknown flag `{flag}`. {USAGE}");
                }
                let path = args
                    .iter()
                    .filter(|a| **a != "--json")
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ");
                Self::Export {
                    path: (!path.is_empty()).then_some(path),
                    json,
                }
            }
            _ => bail!("{USAGE}"),
        })
    }

    /// Runs the command and returns the text to show.
    pub fn execute(
        &self,
        diag: &Diag,
        threshold: &mut ConsoleThreshold,
        console_dropped: u64,
    ) -> anyhow::Result<String> {
        Ok(match self {
            Self::Status => status(diag, *threshold, console_dropped),
            Self::Level { level, target } => {
                let spec = merge_capture(&diag.capture.current(), level, target.as_deref());
                diag.capture.set(&spec)?;
                format!("capture: {}", diag.capture.current())
            }
            Self::Console(new) => {
                *threshold = *new;
                format!("console threshold: {}", new.as_str())
            }
            Self::Tail(n) => render(
                diag,
                &LogQuery {
                    limit: Some(*n),
                    ..LogQuery::default()
                },
            ),
            Self::Grep {
                text,
                level,
                target,
            } => render(
                diag,
                &LogQuery {
                    grep: Some(text.clone()),
                    min_level: *level,
                    targets: target.iter().cloned().collect(),
                    limit: Some(GREP_LIMIT),
                    ..LogQuery::default()
                },
            ),
            Self::Clear => {
                diag.store.clear();
                "log ring cleared".to_string()
            }
            Self::Export { path, json } => {
                let path = match path {
                    Some(p) => expand_home(p),
                    None => default_export_path()?,
                };
                let count = export(diag, &path, *json)?;
                format!("exported {count} records to {}", path.display())
            }
        })
    }
}

fn parse_grep(args: &[&str]) -> anyhow::Result<DebugCommand> {
    let mut text = Vec::new();
    let mut level = None;
    let mut target = None;
    let mut iter = args.iter();
    while let Some(&arg) = iter.next() {
        match arg {
            "--level" => {
                level = Some(parse_level(iter.next().context("--level needs a value")?)?);
            }
            "--target" => {
                target = Some(iter.next().context("--target needs a value")?.to_string());
            }
            word => text.push(word),
        }
    }
    if text.is_empty() {
        bail!("grep needs a search text. {USAGE}");
    }
    Ok(DebugCommand::Grep {
        text: text.join(" "),
        level,
        target,
    })
}

/// Without a target the level replaces the whole spec; with one, only that directive changes.
fn merge_capture(current: &str, level: &str, target: Option<&str>) -> String {
    let Some(target) = target else {
        return level.to_string();
    };
    let mut parts: Vec<String> = current
        .split(',')
        .filter(|d| d.split_once('=').is_none_or(|(t, _)| t != target))
        .map(str::to_string)
        .collect();
    parts.push(format!("{target}={level}"));
    parts.join(",")
}

fn render(diag: &Diag, query: &LogQuery) -> String {
    let mut buf = Vec::new();
    // Writing into a Vec cannot fail.
    let _ = diag.store.export(query, &mut buf, ExportFmt::Text);
    if buf.is_empty() {
        return "(no matching records)".to_string();
    }
    String::from_utf8_lossy(&buf).trim_end().to_string()
}

fn status(diag: &Diag, threshold: ConsoleThreshold, console_dropped: u64) -> String {
    let stats = diag.store.stats();
    let recent = render(
        diag,
        &LogQuery {
            min_level: Some(LogLevel::Info),
            limit: Some(STATUS_RECORDS),
            ..LogQuery::default()
        },
    );
    format!(
        "capture: {}\nconsole threshold: {}\nring: {} records, {} bytes ({} total)\n\
         dropped: {} reentrant, {} panic, {console_dropped} console\n\
         last {STATUS_RECORDS} records at INFO or above:\n{recent}",
        diag.capture.current(),
        threshold.as_str(),
        stats.ring_len,
        stats.ring_bytes,
        stats.total,
        stats.dropped_reentrant,
        stats.dropped_panic,
    )
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn default_export_path() -> anyhow::Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("mini_harness"))
        .or_else(|| home_dir().map(|h| h.join(".mini_harness")))
        .context("no home directory; pass a path: /debug export <path>")?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dir = base.join("logs");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .with_context(|| format!("cannot create {}; pass another path", dir.display()))?;
    Ok(dir.join(format!("debug-{ts}.log")))
}

/// Writes the (already redacted) ring to a new owner-only file. Never overwrites.
fn export(diag: &Diag, path: &Path, json: bool) -> anyhow::Result<usize> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|err| {
        let fix = match err.kind() {
            io::ErrorKind::AlreadyExists => "choose a path that does not exist yet",
            io::ErrorKind::NotFound => "create the parent directory first",
            _ => "choose a writable path",
        };
        anyhow::anyhow!("cannot create {}: {err} ({fix})", path.display())
    })?;
    let format = if json {
        ExportFmt::Jsonl
    } else {
        ExportFmt::Text
    };
    let mut writer = io::BufWriter::new(file);
    let count = diag
        .store
        .export(&LogQuery::default(), &mut writer, format)?;
    writer.flush()?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_diag::DiagConfig;
    use tracing::subscriber::with_default;

    fn line(text: &str) -> ConsoleLine {
        ConsoleLine {
            level: LogLevel::Warn,
            text: text.to_string(),
        }
    }

    fn texts(lines: Vec<ConsoleLine>) -> Vec<String> {
        lines.into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn parses_every_subcommand() {
        let parse = |s| DebugCommand::parse(s).unwrap();
        assert_eq!(parse(""), DebugCommand::Status);
        assert_eq!(
            parse("level DEBUG mh::rpc"),
            DebugCommand::Level {
                level: "debug".into(),
                target: Some("mh::rpc".into())
            }
        );
        assert_eq!(
            parse("console off"),
            DebugCommand::Console(ConsoleThreshold::Off)
        );
        assert_eq!(parse("tail"), DebugCommand::Tail(50));
        assert_eq!(parse("tail 5"), DebugCommand::Tail(5));
        assert_eq!(
            parse("grep reader error --level warn --target mh"),
            DebugCommand::Grep {
                text: "reader error".into(),
                level: Some(LogLevel::Warn),
                target: Some("mh".into())
            }
        );
        assert_eq!(parse("clear"), DebugCommand::Clear);
        assert_eq!(
            parse("export /tmp/a.log --json"),
            DebugCommand::Export {
                path: Some("/tmp/a.log".into()),
                json: true
            }
        );
        for bad in [
            "level loud",
            "level",
            "console info",
            "tail x",
            "grep",
            "grep a --level",
            "export --yaml",
            "nope",
        ] {
            assert!(DebugCommand::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn merges_target_directives() {
        assert_eq!(merge_capture("info,mh=debug", "warn", None), "warn");
        assert_eq!(
            merge_capture("info,mh=debug", "trace", Some("mh")),
            "info,mh=trace"
        );
    }

    #[test]
    fn threshold_levels() {
        assert!(ConsoleThreshold::default().allows(LogLevel::Warn));
        assert!(!ConsoleThreshold::Warn.allows(LogLevel::Info));
        assert!(!ConsoleThreshold::Error.allows(LogLevel::Warn));
        assert!(!ConsoleThreshold::Off.allows(LogLevel::Error));
    }

    #[test]
    fn filter_collapses_consecutive_duplicates() {
        let mut filter = ConsoleLogFilter::default();
        let now = Instant::now();
        assert_eq!(texts(filter.push(line("a"), now)), ["a"]);
        assert!(filter.push(line("a"), now).is_empty());
        assert!(filter.push(line("a"), now).is_empty());
        assert_eq!(filter.next_deadline(), Some(now + FLUSH_AFTER));
        assert_eq!(texts(filter.flush_due(now + FLUSH_AFTER)), ["a (×3)"]);
        assert_eq!(filter.next_deadline(), None);
        assert!(filter.push(line("a"), now).is_empty());
        assert_eq!(texts(filter.push(line("b"), now)), ["a (×4)", "b"]);
    }

    #[test]
    fn filter_rate_limits_with_one_summary() {
        let mut filter = ConsoleLogFilter::default();
        let now = Instant::now();
        let printed: usize = (0..25)
            .map(|i| filter.push(line(&format!("m{i}")), now).len())
            .sum();
        assert_eq!(printed, 10);
        assert_eq!(filter.suppressed_total(), 15);
        assert_eq!(
            texts(filter.flush_due(now + FLUSH_AFTER)),
            ["⚠ 15 more warnings — /debug tail"]
        );
        assert_eq!(
            texts(filter.push(line("later"), now + FLUSH_AFTER)),
            ["later"]
        );
    }

    #[test]
    fn executes_level_and_export() {
        let (layer, diag) = harness_diag::build_layer(DiagConfig::default()).unwrap();
        let subscriber =
            tracing_subscriber::layer::SubscriberExt::with(tracing_subscriber::registry(), layer);
        let dir = tempfile::tempdir().unwrap();
        with_default(subscriber, || {
            tracing::warn!(target: "mh::test", "hello export");
            let mut threshold = ConsoleThreshold::default();
            let mut run = |cmd: &str| {
                DebugCommand::parse(cmd)
                    .unwrap()
                    .execute(&diag, &mut threshold, 0)
            };

            assert!(run("").unwrap().contains("hello export"));
            run("level trace mh").unwrap();
            assert_eq!(diag.capture.current(), "info,mh=trace");

            let path = dir.path().join("out.log");
            let cmd = format!("export {}", path.display());
            assert!(run(&cmd).unwrap().contains("exported 1 records"));
            assert!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("hello export")
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);

                let link = dir.path().join("link.log");
                std::os::unix::fs::symlink(dir.path().join("target"), &link).unwrap();
                assert!(run(&format!("export {}", link.display())).is_err());
                assert!(!dir.path().join("target").exists());
            }
            // Existing files are never overwritten.
            assert!(run(&cmd).is_err());

            run("clear").unwrap();
            assert_eq!(run("tail").unwrap(), "(no matching records)");
        });
    }
}
