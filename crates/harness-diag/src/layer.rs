//! The capturing layer: bounded formatting, redaction and containment.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_core::fleet::redact::redact_secrets;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::record::{LogLevel, LogRecord};
use crate::store::LogStore;

const REDACTED: &str = "[REDACTED]";
const SENSITIVE_KEYS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "api_key",
    "api-key",
    "apikey",
    "private_key",
    "cookie",
    "bearer",
];
/// Usage counters that contain "token" but never carry a credential.
const TOKEN_COUNT_KEYS: &[&str] = &[
    "max_tokens",
    "prompt_tokens",
    "input_tokens",
    "output_tokens",
    "completion_tokens",
    "total_tokens",
    "reasoning_tokens",
    "cached_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];
/// Extra input formatted beyond `msg_max` so redaction sees secrets that straddle the cap.
const REDACT_SLACK: usize = 4 * 1024;
const TRUNCATED_SUFFIX: &str = "…";

thread_local! {
    static IN_LAYER: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is inside the layer.
pub(crate) fn in_layer() -> bool {
    IN_LAYER.try_with(Cell::get).unwrap_or(false)
}

struct Reentrancy;

impl Reentrancy {
    /// `None` when already inside the layer or the thread is exiting.
    fn enter() -> Option<Self> {
        match IN_LAYER.try_with(|flag| flag.replace(true)) {
            Ok(false) => Some(Self),
            _ => None,
        }
    }
}

impl Drop for Reentrancy {
    fn drop(&mut self) {
        let _ = IN_LAYER.try_with(|flag| flag.set(false));
    }
}

/// `fmt::Write` sink that silently discards everything past `max` bytes.
struct LimitedWriter {
    buf: String,
    max: usize,
    truncated: bool,
}

impl LimitedWriter {
    fn new(max: usize) -> Self {
        Self {
            buf: String::new(),
            max,
            truncated: false,
        }
    }
}

impl Write for LimitedWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.truncated {
            return Ok(());
        }
        let room = self.max - self.buf.len();
        if s.len() <= room {
            self.buf.push_str(s);
        } else {
            self.buf.push_str(&s[..floor_boundary(s, room)]);
            self.truncated = true;
        }
        Ok(())
    }
}

fn floor_boundary(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Removes ANSI CSI sequences, which would otherwise hide secret word boundaries.
fn strip_csi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Redacts first (it relies on real newlines), then flattens control characters and caps.
fn clean(raw: LimitedWriter, msg_max: usize) -> String {
    let mut text = raw.buf;
    // Drop a word cut by the raw cap: redaction may not recognize half a secret.
    if raw.truncated
        && let Some(cut) = text.rfind(char::is_whitespace)
        && cut >= msg_max
    {
        text.truncate(cut);
    }
    let redacted = redact_secrets(&strip_csi(&text));

    let mut out = LimitedWriter::new(msg_max);
    for c in redacted.chars() {
        let c = match c {
            '\n' => '⏎',
            '\t' => '\t',
            c if c.is_control() => continue,
            c => c,
        };
        let _ = out.write_char(c);
        if out.truncated {
            break;
        }
    }
    if out.truncated || raw.truncated {
        let keep = floor_boundary(&out.buf, msg_max.saturating_sub(TRUNCATED_SUFFIX.len()));
        out.buf.truncate(keep);
        out.buf.push_str(TRUNCATED_SUFFIX);
    }
    out.buf
}

/// Formats, redacts and caps one value.
pub(crate) fn sanitize(value: fmt::Arguments<'_>, msg_max: usize) -> String {
    let mut raw = LimitedWriter::new(msg_max.saturating_add(REDACT_SLACK));
    let _ = raw.write_fmt(value);
    clean(raw, msg_max)
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    !TOKEN_COUNT_KEYS.contains(&lower.as_str())
        && SENSITIVE_KEYS.iter().any(|needle| lower.contains(needle))
}

struct FieldVisitor {
    msg_max: usize,
    message: String,
    fields: BTreeMap<String, String>,
}

impl FieldVisitor {
    fn new(msg_max: usize) -> Self {
        Self {
            msg_max,
            message: String::new(),
            fields: BTreeMap::new(),
        }
    }

    fn add(&mut self, field: &Field, value: fmt::Arguments<'_>) {
        let name = field.name();
        if name == "message" {
            self.message = sanitize(value, self.msg_max);
        } else if is_sensitive_key(name) {
            self.fields.insert(name.to_string(), REDACTED.to_string());
        } else {
            self.fields
                .insert(name.to_string(), sanitize(value, self.msg_max));
        }
    }
}

impl Visit for FieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.add(field, format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.add(field, format_args!("{value:?}"));
    }
}

/// The `tab` field of a span, inherited by events inside it.
struct SpanTab(String);

/// Captures events into a [`LogStore`].
pub struct LogLayer {
    store: LogStore,
}

impl LogLayer {
    pub fn new(store: LogStore) -> Self {
        Self { store }
    }

    /// Runs `f` with recursion protection and panic containment.
    fn guarded(&self, f: impl FnOnce()) {
        let Some(_guard) = Reentrancy::enter() else {
            self.store.count_reentrant();
            return;
        };
        if catch_unwind(AssertUnwindSafe(f)).is_err() {
            self.store.count_panic();
        }
    }

    fn capture<S>(&self, event: &Event<'_>, ctx: &Context<'_, S>)
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let mut visitor = FieldVisitor::new(self.store.msg_max());
        event.record(&mut visitor);

        let mut names = Vec::new();
        let mut tab = None;
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                names.push(span.name());
                if let Some(SpanTab(value)) = span.extensions().get::<SpanTab>() {
                    tab = Some(value.clone());
                }
            }
        }
        if let Some(tab) = tab {
            visitor.fields.entry("tab".to_string()).or_insert(tab);
        }

        let meta = event.metadata();
        self.store.push(LogRecord {
            seq: 0,
            ts_ms: now_ms(),
            level: LogLevel::from(meta.level()),
            target: meta.target().to_string(),
            file_line: meta
                .file()
                .map(|file| format!("{file}:{}", meta.line().unwrap_or(0))),
            message: visitor.message,
            fields: visitor.fields,
            scope: (!names.is_empty()).then(|| names.join(":")),
        });
    }

    fn remember_tab<S>(&self, id: &Id, ctx: &Context<'_, S>, record: impl FnOnce(&mut TabVisitor))
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let mut visitor = TabVisitor(None);
        record(&mut visitor);
        if let (Some(tab), Some(span)) = (visitor.0, ctx.span(id)) {
            span.extensions_mut().replace(SpanTab(tab));
        }
    }
}

/// Picks out only the `tab` span field, so no other value is ever formatted.
struct TabVisitor(Option<String>);

impl Visit for TabVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "tab" {
            self.0 = Some(sanitize(format_args!("{value:?}"), 64));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "tab" {
            self.0 = Some(sanitize(format_args!("{value}"), 64));
        }
    }
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        self.guarded(|| self.remember_tab(id, &ctx, |v| attrs.record(v)));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        self.guarded(|| self.remember_tab(id, &ctx, |v| values.record(v)));
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        self.guarded(|| self.capture(event, &ctx));
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
