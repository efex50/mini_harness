//! asciinema v2 (`.cast`) format: header, events, bounded streaming reader and capped writer.
//!
//! Pure format code with no filesystem or async dependencies, shared by the server's shell
//! recordings and (later) client-side recording export and playback.

use std::collections::BTreeMap;
use std::io::{BufRead, ErrorKind, Write};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// The only asciicast version this module reads and writes.
pub const CAST_VERSION: u8 = 2;
/// Default total size cap applied by [`CastReader`] (64 MiB).
pub const DEFAULT_MAX_CAST_BYTES: u64 = 64 * 1024 * 1024;
/// Default per-line size cap applied by [`CastReader`] (1 MiB).
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;
/// Output event appended by [`CastWriter`] when the size cap is reached.
pub const TRUNCATED_MARKER: &str = "\r\n[recording truncated]\r\n";

/// First line of a `.cast` file. Unknown header keys are ignored when reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastHeader {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl CastHeader {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            version: CAST_VERSION,
            width,
            height,
            timestamp: None,
            env: None,
            title: None,
        }
    }

    /// Checks that the header describes a playable v2 recording.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.version != CAST_VERSION {
            bail!(
                "unsupported asciicast version {} (convert the file to asciicast v2)",
                self.version
            );
        }
        if self.width == 0 || self.height == 0 {
            bail!(
                "invalid asciicast terminal size {}x{} (width and height must be at least 1)",
                self.width,
                self.height
            );
        }
        Ok(())
    }
}

/// Event codes defined by asciicast v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastEventKind {
    /// `"o"`: terminal output.
    Output,
    /// `"i"`: terminal input.
    Input,
    /// `"m"`: marker (data is the label).
    Marker,
    /// `"r"`: resize (data is `COLSxROWS`).
    Resize,
}

impl CastEventKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Output => "o",
            Self::Input => "i",
            Self::Marker => "m",
            Self::Resize => "r",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "o" => Some(Self::Output),
            "i" => Some(Self::Input),
            "m" => Some(Self::Marker),
            "r" => Some(Self::Resize),
            _ => None,
        }
    }
}

/// One `[time, code, data]` event line.
#[derive(Debug, Clone, PartialEq)]
pub struct CastEvent {
    /// Seconds since the start of the recording.
    pub time: f64,
    pub kind: CastEventKind,
    pub data: String,
}

/// Parses the `COLSxROWS` payload of a resize event.
pub fn parse_resize(data: &str) -> Option<(u16, u16)> {
    let (cols, rows) = data.split_once('x')?;
    let cols: u16 = cols.parse().ok()?;
    let rows: u16 = rows.parse().ok()?;
    (cols > 0 && rows > 0).then_some((cols, rows))
}

/// Serializes one event as a newline-terminated JSON line.
/// Returns `None` for a non-finite time, which JSON cannot represent.
pub fn format_event_line(time: f64, kind: CastEventKind, data: &str) -> Option<String> {
    if !time.is_finite() {
        return None;
    }
    let mut line = serde_json::to_string(&(time, kind.code(), data)).ok()?;
    line.push('\n');
    Some(line)
}

/// Converts an elapsed duration to event seconds with microsecond precision.
pub fn round_elapsed(d: Duration) -> f64 {
    ((d.as_secs_f64() * 1_000_000.0).round()) / 1_000_000.0
}

/// Streaming UTF-8 decoder that buffers incomplete trailing multibyte sequences across chunks
/// and lossily replaces only genuinely invalid byte sequences with U+FFFD.
#[derive(Default)]
pub struct Utf8ChunkDecoder {
    pending: Vec<u8>,
}

impl Utf8ChunkDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let owned;
        let buf: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            let mut combined = std::mem::take(&mut self.pending);
            combined.extend_from_slice(chunk);
            owned = combined;
            &owned
        };

        let mut out = String::with_capacity(buf.len());
        let mut pos = 0;
        while pos < buf.len() {
            match std::str::from_utf8(&buf[pos..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    pos = buf.len();
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&buf[pos..pos + valid_len])
                            .expect("slice up to valid_up_to is valid UTF-8");
                        out.push_str(valid);
                        pos += valid_len;
                    }
                    match err.error_len() {
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            pos += bad_len;
                        }
                        None => {
                            self.pending.extend_from_slice(&buf[pos..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let pending = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&pending).into_owned()
    }
}

/// Size limits enforced while reading untrusted recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CastLimits {
    /// Maximum bytes consumed from the whole file, newlines included.
    pub max_bytes: u64,
    /// Maximum bytes in a single line, newline excluded.
    pub max_line_bytes: usize,
}

impl Default for CastLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_CAST_BYTES,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        }
    }
}

/// Streaming `.cast` reader that never buffers more than one capped line.
///
/// Blank lines and unknown event codes are skipped. Iteration stops after the first error.
pub struct CastReader<R> {
    inner: R,
    limits: CastLimits,
    header: CastHeader,
    consumed: u64,
    line_no: u64,
    buf: Vec<u8>,
    done: bool,
}

impl<R: BufRead> CastReader<R> {
    /// Reads and validates the header line.
    pub fn new(inner: R, limits: CastLimits) -> anyhow::Result<Self> {
        let mut reader = Self {
            inner,
            limits,
            header: CastHeader::new(0, 0),
            consumed: 0,
            line_no: 0,
            buf: Vec::new(),
            done: false,
        };
        if !reader.read_line()? {
            bail!("empty asciicast file (expected a v2 header line)");
        }
        let header: CastHeader = serde_json::from_slice(&reader.buf)
            .context("invalid asciicast v2 header (line 1 must be a JSON object)")?;
        header.validate()?;
        reader.header = header;
        Ok(reader)
    }

    pub fn header(&self) -> &CastHeader {
        &self.header
    }

    /// Returns the next event, or `None` at end of file.
    pub fn next_event(&mut self) -> anyhow::Result<Option<CastEvent>> {
        if self.done {
            return Ok(None);
        }
        let result = self.read_event();
        if !matches!(result, Ok(Some(_))) {
            self.done = true;
        }
        result
    }

    fn read_event(&mut self) -> anyhow::Result<Option<CastEvent>> {
        loop {
            if !self.read_line()? {
                return Ok(None);
            }
            if self.buf.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let line_no = self.line_no;
            let (time, code, data): (f64, String, String) = serde_json::from_slice(&self.buf)
                .with_context(|| format!("invalid asciicast event on line {line_no}"))?;
            if !time.is_finite() || time < 0.0 {
                bail!("invalid asciicast event time on line {line_no}");
            }
            let Some(kind) = CastEventKind::from_code(&code) else {
                continue;
            };
            if kind == CastEventKind::Resize && parse_resize(&data).is_none() {
                bail!("invalid asciicast resize on line {line_no} (expected COLSxROWS)");
            }
            return Ok(Some(CastEvent { time, kind, data }));
        }
    }

    /// Reads one line (without its newline) into `self.buf`; `false` means end of file.
    fn read_line(&mut self) -> anyhow::Result<bool> {
        self.buf.clear();
        let mut read_any = false;
        loop {
            let chunk = match self.inner.fill_buf() {
                Ok(chunk) => chunk,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err).context("failed to read asciicast data"),
            };
            if chunk.is_empty() {
                if read_any {
                    self.line_no += 1;
                }
                return Ok(read_any);
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let content = newline.unwrap_or(chunk.len());
            let used = newline.map_or(chunk.len(), |i| i + 1);
            self.consumed = self.consumed.saturating_add(used as u64);
            if self.consumed > self.limits.max_bytes {
                bail!(
                    "asciicast exceeds the {} byte limit (raise CastLimits::max_bytes)",
                    self.limits.max_bytes
                );
            }
            if self.buf.len().saturating_add(content) > self.limits.max_line_bytes {
                bail!(
                    "asciicast line {} exceeds the {} byte limit (raise CastLimits::max_line_bytes)",
                    self.line_no + 1,
                    self.limits.max_line_bytes
                );
            }
            self.buf.extend_from_slice(&chunk[..content]);
            self.inner.consume(used);
            read_any = true;
            if newline.is_some() {
                self.line_no += 1;
                return Ok(true);
            }
        }
    }
}

impl<R: BufRead> Iterator for CastReader<R> {
    type Item = anyhow::Result<CastEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_event().transpose()
    }
}

/// `.cast` writer with a total size cap.
///
/// When an event would leave no room for [`TRUNCATED_MARKER`], the marker is written instead and
/// all later events are discarded. Event write errors are ignored (recording is best-effort).
pub struct CastWriter<W: Write> {
    inner: W,
    bytes_written: u64,
    max_bytes: u64,
    truncated: bool,
    dirty: bool,
}

impl<W: Write> CastWriter<W> {
    /// Writes and flushes the header line. The header is written even if it exceeds `max_bytes`.
    pub fn new(mut inner: W, header: &CastHeader, max_bytes: u64) -> anyhow::Result<Self> {
        let mut line =
            serde_json::to_string(header).context("failed to serialize asciicast v2 header")?;
        line.push('\n');
        inner
            .write_all(line.as_bytes())
            .context("failed to write asciicast header")?;
        inner.flush().context("failed to flush asciicast header")?;
        Ok(Self {
            inner,
            bytes_written: line.len() as u64,
            max_bytes,
            truncated: false,
            dirty: false,
        })
    }

    /// Appends one event; empty `data` is skipped.
    pub fn write_event(&mut self, time: f64, kind: CastEventKind, data: &str) {
        if self.truncated || data.is_empty() {
            return;
        }
        let Some(line) = format_event_line(time, kind, data) else {
            return;
        };
        let Some(marker) = format_event_line(time, CastEventKind::Output, TRUNCATED_MARKER) else {
            return;
        };
        let needed = (line.len() as u64).saturating_add(marker.len() as u64);
        if self.bytes_written.saturating_add(needed) > self.max_bytes {
            self.truncated = true;
            if self.bytes_written.saturating_add(marker.len() as u64) <= self.max_bytes
                && self.inner.write_all(marker.as_bytes()).is_ok()
            {
                self.bytes_written = self.bytes_written.saturating_add(marker.len() as u64);
                self.dirty = true;
            }
            return;
        }
        if self.inner.write_all(line.as_bytes()).is_ok() {
            self.bytes_written = self.bytes_written.saturating_add(line.len() as u64);
            self.dirty = true;
        }
    }

    /// Flushes if anything was written since the last flush.
    pub fn flush(&mut self) {
        if self.dirty {
            let _ = self.inner.flush();
            self.dirty = false;
        }
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(data: &[u8], limits: CastLimits) -> anyhow::Result<Vec<CastEvent>> {
        CastReader::new(data, limits)?.collect()
    }

    const HEADER: &str = "{\"version\":2,\"width\":80,\"height\":24}\n";

    #[test]
    fn header_is_validated() {
        for bad in [
            "",
            "not json\n",
            "{\"version\":1,\"width\":80,\"height\":24}\n",
            "{\"version\":2,\"width\":0,\"height\":24}\n",
            "{\"version\":2,\"width\":80,\"height\":0}\n",
            "{\"version\":2,\"width\":80}\n",
        ] {
            assert!(
                CastReader::new(bad.as_bytes(), CastLimits::default()).is_err(),
                "accepted {bad:?}"
            );
        }
        // Unknown keys written by other recorders are ignored.
        let extra = "{\"version\":2,\"width\":80,\"height\":24,\"duration\":1.5,\"theme\":{}}\n";
        let reader = CastReader::new(extra.as_bytes(), CastLimits::default()).unwrap();
        assert_eq!(reader.header(), &CastHeader::new(80, 24));
    }

    #[test]
    fn all_event_kinds_round_trip() {
        let mut header = CastHeader::new(100, 30);
        header.timestamp = Some(1_700_000_000);
        header.env = Some(BTreeMap::from([("TERM".into(), "xterm-256color".into())]));
        header.title = Some("t".into());
        let events = [
            (0.0, CastEventKind::Output, "hi \u{1F980}\r\n\u{1b}[0m"),
            (0.5, CastEventKind::Input, "ls\n"),
            (1.0, CastEventKind::Marker, "chapter"),
            (1.5, CastEventKind::Resize, "120x40"),
        ];
        let mut writer = CastWriter::new(Vec::new(), &header, u64::MAX).unwrap();
        for (time, kind, data) in events {
            writer.write_event(time, kind, data);
        }
        writer.write_event(f64::NAN, CastEventKind::Output, "skipped");
        writer.write_event(2.0, CastEventKind::Output, "");
        assert_eq!(writer.bytes_written(), writer.get_ref().len() as u64);

        let reader = CastReader::new(writer.get_ref().as_slice(), CastLimits::default()).unwrap();
        assert_eq!(reader.header(), &header);
        let got: Vec<CastEvent> = reader.map(Result::unwrap).collect();
        let want: Vec<CastEvent> = events
            .iter()
            .map(|&(time, kind, data)| CastEvent {
                time,
                kind,
                data: data.to_string(),
            })
            .collect();
        assert_eq!(got, want);
        assert_eq!(parse_resize("120x40"), Some((120, 40)));
    }

    #[test]
    fn skips_blank_and_unknown_lines_and_rejects_malformed_ones() {
        let ok = format!("{HEADER}\n[0.1,\"z\",\"?\"]\n[0.2,\"o\",\"a\"]");
        let events = read(ok.as_bytes(), CastLimits::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "a");

        for bad in ["[0.1,\"o\"]", "[-1,\"o\",\"a\"]", "[0,\"r\",\"80\"]", "{}"] {
            let data = format!("{HEADER}{bad}\n[1,\"o\",\"after\"]\n");
            let mut reader = CastReader::new(data.as_bytes(), CastLimits::default()).unwrap();
            assert!(reader.next_event().is_err(), "accepted {bad:?}");
            assert!(reader.next_event().unwrap().is_none(), "not fused: {bad:?}");
        }
    }

    #[test]
    fn utf8_split_across_chunks_survives_round_trip() {
        let bytes = "a\u{1F980}\u{20AC}z".as_bytes();
        for split in 0..=bytes.len() {
            let mut decoder = Utf8ChunkDecoder::new();
            let mut writer =
                CastWriter::new(Vec::new(), &CastHeader::new(80, 24), u64::MAX).unwrap();
            for chunk in [&bytes[..split], &bytes[split..]] {
                writer.write_event(0.0, CastEventKind::Output, &decoder.push(chunk));
            }
            assert_eq!(decoder.finish(), "");
            let text: String = read(writer.get_ref(), CastLimits::default())
                .unwrap()
                .into_iter()
                .map(|e| e.data)
                .collect();
            assert_eq!(text, "a\u{1F980}\u{20AC}z", "split at {split}");
        }
    }

    #[test]
    fn reader_enforces_size_and_line_limits() {
        let data = format!("{HEADER}[0,\"o\",\"{}\"]\n", "x".repeat(200));
        let exact = CastLimits {
            max_bytes: data.len() as u64,
            max_line_bytes: data.len() - HEADER.len() - 1,
        };
        // A tiny BufRead buffer exercises lines spanning many fills.
        let buffered = std::io::BufReader::with_capacity(7, data.as_bytes());
        assert_eq!(CastReader::new(buffered, exact).unwrap().count(), 1);

        let short_file = CastLimits {
            max_bytes: exact.max_bytes - 1,
            ..exact
        };
        let err = read(data.as_bytes(), short_file).unwrap_err().to_string();
        assert!(err.contains("max_bytes"), "{err}");

        let short_line = CastLimits {
            max_line_bytes: exact.max_line_bytes - 1,
            ..exact
        };
        let err = read(data.as_bytes(), short_line).unwrap_err().to_string();
        assert!(err.contains("max_line_bytes"), "{err}");

        // An endless line without a newline is rejected rather than buffered.
        let endless = std::io::BufReader::new(std::io::repeat(b'x'));
        assert!(CastReader::new(endless, CastLimits::default()).is_err());
    }

    #[test]
    fn writer_truncates_at_cap_with_marker() {
        let mut writer = CastWriter::new(Vec::new(), &CastHeader::new(80, 24), 200).unwrap();
        writer.write_event(0.0, CastEventKind::Output, "first");
        writer.write_event(0.1, CastEventKind::Output, &"x".repeat(500));
        writer.write_event(0.2, CastEventKind::Output, "after");
        assert!(writer.truncated());
        assert!(writer.bytes_written() <= 200);
        let events = read(writer.get_ref(), CastLimits::default()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].data, TRUNCATED_MARKER);
    }
}
