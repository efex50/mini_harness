//! Lossless, redacted `.mhrec.jsonl` event recording and deterministic `.cast` export.
//!
//! Secrets can be split across streaming deltas, so delta text is held until a line is complete
//! (and until a private-key block closes) before it is redacted and written.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufWriter, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use harness_core::cast::{
    CastEventKind, CastHeader, CastWriter, DEFAULT_MAX_CAST_BYTES, round_elapsed,
};
use harness_core::fleet::redact::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{BlockId, BlockKind, FinishStatus, NoticeLevel, ReplEvent, TranscriptOp};
use crate::reducer::strip_controls;

/// Held delta text is written out regardless once it grows this large.
const MAX_HELD: usize = 256 * 1024;
const CAST_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedEvent {
    /// Seconds since the recording started.
    pub t: f64,
    pub event: ReplEvent,
}

pub struct EventRecorder<W: Write> {
    out: W,
    started: Instant,
    last_t: f64,
    held: BTreeMap<BlockId, String>,
}

impl EventRecorder<BufWriter<File>> {
    /// Creates a new private recording file; refuses to overwrite or follow a symlink.
    pub fn create(path: &Path) -> anyhow::Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options
            .open(path)
            .with_context(|| format!("cannot create recording {}", path.display()))?;
        Ok(Self::new(BufWriter::new(file)))
    }
}

/// Length of the prefix of `held` that is safe to redact and write now.
fn ready_len(held: &str) -> usize {
    let mut ready = held.rfind('\n').map_or(0, |i| i + 1);
    if let Some(begin) = held[..ready].rfind("-----BEGIN")
        && held[begin..ready].contains("PRIVATE KEY")
        && !held[begin..ready].contains("-----END")
    {
        ready = begin;
    }
    ready
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(s) => *s = redact_secrets(s),
        Value::Array(items) => items.iter_mut().for_each(redact_value),
        Value::Object(map) => map.values_mut().for_each(redact_value),
        _ => {}
    }
}

impl<W: Write> EventRecorder<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            started: Instant::now(),
            last_t: 0.0,
            held: BTreeMap::new(),
        }
    }

    pub fn record(&mut self, event: &ReplEvent) -> anyhow::Result<()> {
        self.record_at(self.started.elapsed(), event)
    }

    /// Records an event at an explicit offset from the start.
    pub fn record_at(&mut self, elapsed: Duration, event: &ReplEvent) -> anyhow::Result<()> {
        self.last_t = round_elapsed(elapsed).max(self.last_t);
        match event {
            ReplEvent::Transcript(TranscriptOp::Delta { id, text }) => {
                let held = self.held.entry(*id).or_default();
                held.push_str(text);
                let mut ready = ready_len(held);
                if held.len() > MAX_HELD {
                    ready = held.len();
                }
                if ready > 0 {
                    let rest = held.split_off(ready);
                    let text = std::mem::replace(held, rest);
                    self.write_delta(*id, text)?;
                }
                return Ok(());
            }
            ReplEvent::Transcript(TranscriptOp::Finish { id, .. }) => self.release(*id)?,
            ReplEvent::Transcript(TranscriptOp::Clear) => self.release_all()?,
            _ => {}
        }
        self.write_event(event)
    }

    /// Writes any held text and returns the writer. Dropping without this loses partial lines.
    pub fn finish(mut self) -> anyhow::Result<W> {
        self.release_all()?;
        self.out.flush().context("failed to flush recording")?;
        Ok(self.out)
    }

    fn release(&mut self, id: BlockId) -> anyhow::Result<()> {
        match self.held.remove(&id) {
            Some(text) if !text.is_empty() => self.write_delta(id, text),
            _ => Ok(()),
        }
    }

    fn release_all(&mut self) -> anyhow::Result<()> {
        while let Some(&id) = self.held.keys().next() {
            self.release(id)?;
        }
        Ok(())
    }

    fn write_delta(&mut self, id: BlockId, text: String) -> anyhow::Result<()> {
        self.write_event(&ReplEvent::Transcript(TranscriptOp::Delta { id, text }))
    }

    fn write_event(&mut self, event: &ReplEvent) -> anyhow::Result<()> {
        let mut value = serde_json::to_value(event).context("failed to serialize event")?;
        redact_value(&mut value);
        let mut line = serde_json::to_vec(&serde_json::json!({ "t": self.last_t, "event": value }))
            .context("failed to serialize event")?;
        line.push(b'\n');
        self.out
            .write_all(&line)
            .context("failed to write recording")?;
        self.out.flush().context("failed to flush recording")
    }
}

/// Reads a recording, refusing files over the `.cast` size limit.
pub fn read_recording(reader: impl BufRead) -> anyhow::Result<Vec<RecordedEvent>> {
    let mut text = String::new();
    reader
        .take(DEFAULT_MAX_CAST_BYTES + 1)
        .read_to_string(&mut text)
        .context("failed to read recording")?;
    if text.len() as u64 > DEFAULT_MAX_CAST_BYTES {
        bail!("recording exceeds the {DEFAULT_MAX_CAST_BYTES} byte limit");
    }
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("invalid recording event on line {}", i + 1))
        })
        .collect()
}

/// Terminal-safe text: no control sequences, CRLF line endings.
fn screen(text: &str) -> String {
    strip_controls(text).replace('\n', "\r\n")
}

fn render(event: &ReplEvent) -> Option<String> {
    Some(match event {
        ReplEvent::Transcript(TranscriptOp::Append { block }) => {
            let label = match block.kind {
                BlockKind::User => "user",
                BlockKind::Assistant => "assistant",
                BlockKind::Thought => "thought",
                BlockKind::Tool => "tool",
                BlockKind::Error => "error",
                BlockKind::System => "system",
            };
            let title = block.title.as_deref().map(screen).unwrap_or_default();
            format!("\r\n▍{label} {title}\r\n{}", screen(&block.text))
        }
        ReplEvent::Transcript(TranscriptOp::Delta { text, .. }) => screen(text),
        ReplEvent::Transcript(TranscriptOp::Finish { status, .. }) => match status {
            FinishStatus::Complete => "\r\n".to_string(),
            FinishStatus::Failed => "\r\n[failed]\r\n".to_string(),
            FinishStatus::Interrupted => "\r\n[interrupted]\r\n".to_string(),
        },
        ReplEvent::Transcript(TranscriptOp::Clear) => "\u{1b}[2J\u{1b}[H".to_string(),
        ReplEvent::Notice { level, text } => {
            let label = match level {
                NoticeLevel::Info => "info",
                NoticeLevel::Warn => "warning",
                NoticeLevel::Error => "error",
            };
            format!("[{label}] {}\r\n", screen(text))
        }
        ReplEvent::ApprovalRequested(view) => format!(
            "[approval #{}] {}: {}\r\n",
            view.id,
            screen(&view.tool),
            screen(&view.summary)
        ),
        _ => return None,
    })
}

/// Renders a recording as asciicast v2. The same events always produce the same bytes.
pub fn export_cast(
    events: &[RecordedEvent],
    width: u16,
    height: u16,
    mut out: impl Write,
) -> anyhow::Result<()> {
    let header = CastHeader::new(width, height);
    header.validate()?;
    let mut cast = CastWriter::new(Vec::new(), &header, DEFAULT_MAX_CAST_BYTES)?;
    for recorded in events {
        if let ReplEvent::Transcript(TranscriptOp::Append { block }) = &recorded.event
            && block.kind == BlockKind::User
        {
            cast.write_event(recorded.t, CastEventKind::Marker, "prompt");
        }
        let Some(text) = render(&recorded.event) else {
            continue;
        };
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut take = rest.len().min(CAST_CHUNK);
            while !rest.is_char_boundary(take) {
                take -= 1;
            }
            cast.write_event(recorded.t, CastEventKind::Output, &rest[..take]);
            rest = &rest[take..];
        }
    }
    out.write_all(cast.get_ref())
        .context("failed to write cast")?;
    out.flush().context("failed to flush cast")
}

#[cfg(test)]
mod tests {
    use harness_core::cast::{CastLimits, CastReader};

    use super::*;
    use crate::reducer::TranscriptReducer;

    fn delta(id: u64, text: &str) -> ReplEvent {
        ReplEvent::Transcript(TranscriptOp::Delta {
            id: BlockId(id),
            text: text.into(),
        })
    }

    fn written(events: &[ReplEvent]) -> Vec<u8> {
        let mut recorder = EventRecorder::new(Vec::new());
        for (i, event) in events.iter().enumerate() {
            recorder
                .record_at(Duration::from_millis(i as u64 * 100), event)
                .unwrap();
        }
        recorder.finish().unwrap()
    }

    #[test]
    fn jsonl_and_cast_round_trip_deterministically() {
        let mut reducer = TranscriptReducer::new();
        let mut events: Vec<ReplEvent> = reducer
            .push_complete(BlockKind::User, None, "hi 🦀\nthere")
            .into_iter()
            .map(ReplEvent::Transcript)
            .collect();
        events.push(ReplEvent::Notice {
            level: NoticeLevel::Warn,
            text: "careful \u{1b}]52;c;x\u{7}".into(),
        });
        events.push(ReplEvent::ApprovalResolved { id: 3 });
        events.push(ReplEvent::HistoryAppend("hi".into()));

        let bytes = written(&events);
        let read = read_recording(bytes.as_slice()).unwrap();
        let text_of = |evs: &[&ReplEvent]| {
            evs.iter()
                .filter_map(|e| match e {
                    ReplEvent::Transcript(TranscriptOp::Delta { text, .. }) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        let got: Vec<&ReplEvent> = read.iter().map(|r| &r.event).collect();
        assert_eq!(text_of(&got), "hi 🦀\nthere");
        assert_eq!(
            got.len(),
            events.len() + 1,
            "one delta split at its newline"
        );
        for event in events
            .iter()
            .filter(|e| !matches!(e, ReplEvent::Transcript(TranscriptOp::Delta { .. })))
        {
            assert!(got.contains(&event), "missing {event:?}");
        }
        assert!(read.windows(2).all(|w| w[0].t <= w[1].t));

        let mut first = Vec::new();
        export_cast(&read, 80, 24, &mut first).unwrap();
        let mut second = Vec::new();
        export_cast(&read, 80, 24, &mut second).unwrap();
        assert_eq!(first, second);
        let cast: Vec<_> = CastReader::new(first.as_slice(), CastLimits::default())
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(cast[0].kind, CastEventKind::Marker);
        let output: String = cast
            .iter()
            .filter(|e| e.kind == CastEventKind::Output)
            .map(|e| e.data.as_str())
            .collect();
        assert!(output.contains("hi 🦀\r\nthere"), "{output:?}");
        assert!(output.contains("[warning] careful ]52;c;x"));
        assert!(!output.contains('\u{1b}') && !output.contains('\u{7}'));
    }

    #[test]
    fn redacts_secrets_even_when_split_across_deltas() {
        let events = [
            delta(1, "key mht_01234567"),
            delta(1, "89abcdef end\n-----BEGIN PRIVATE KEY-----\n"),
            delta(1, "MIIsecretbody\n"),
            delta(1, "-----END PRIVATE KEY-----\npassword=hun"),
            delta(1, "ter2"),
            ReplEvent::Transcript(TranscriptOp::Finish {
                id: BlockId(1),
                status: FinishStatus::Complete,
            }),
            ReplEvent::HistoryAppend("Bearer abcdef123".into()),
        ];
        let out = String::from_utf8(written(&events)).unwrap();
        for secret in [
            "01234567",
            "89abcdef",
            "MIIsecretbody",
            "hun",
            "ter2",
            "abcdef123",
        ] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
        assert!(out.contains("[REDACTED]"));
        assert_eq!(read_recording(out.as_bytes()).unwrap().len(), 5);
    }

    #[test]
    fn finish_writes_held_partial_lines() {
        let out = written(&[delta(1, "no newline")]);
        let read = read_recording(out.as_slice()).unwrap();
        assert_eq!(read[0].event, delta(1, "no newline"));
    }

    #[test]
    fn create_refuses_to_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.mhrec.jsonl");
        EventRecorder::create(&path).unwrap().finish().unwrap();
        assert!(EventRecorder::create(&path).is_err());
    }
}
