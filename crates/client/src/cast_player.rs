//! Asciinema v2 (.cast) playback engine with vt100 keyframe seeking.
//!
//! The loader streams the recording through harness_core::cast, validates the
//! header, and builds periodic vt100 snapshots while simultaneously sanitizing
//! every output event through AnsiFilter. Playback and seeking only ever emit
//! sanitized bytes, so a hostile recording can only change pixels.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, bail};
use harness_core::cast::{
    CastEventKind, CastHeader, CastLimits, CastReader, DEFAULT_MAX_CAST_BYTES, TRUNCATED_MARKER,
    parse_resize,
};

use crate::ansi_filter::AnsiFilter;

/// Largest terminal width accepted from a recording (wider values are clamped).
pub const MAX_CAST_WIDTH: u16 = 500;
/// Largest terminal height accepted from a recording (taller values are clamped).
pub const MAX_CAST_HEIGHT: u16 = 200;
/// Largest recording file accepted by CastPlayer::load.
pub const MAX_CAST_FILE_BYTES: u64 = DEFAULT_MAX_CAST_BYTES;
/// Nominal seconds between keyframes.
pub const KEYFRAME_INTERVAL_SECS: f64 = 5.0;
/// Output byte budget between keyframes.
pub const KEYFRAME_OUTPUT_BYTES: usize = 64 * 1024;

const TIME_EPSILON: f64 = 1e-9;

/// One named marker from a recording.
#[derive(Debug, Clone, PartialEq)]
pub struct CastMarker {
    pub time: f64,
    pub label: String,
}

/// One playback frame ready to be base64 encoded and sent to nvim_open_term.
#[derive(Debug, Clone, PartialEq)]
pub struct CastFrame {
    /// Sanitized terminal bytes.
    pub data: Vec<u8>,
    /// Current playback position in recording seconds.
    pub elapsed: f64,
    /// Total recording duration in seconds.
    pub duration: f64,
    /// Whether playback is still running after this frame.
    pub playing: bool,
}

impl CastFrame {
    /// Base64 encodes the frame payload for the JSON transport used by cast.lua.
    pub fn base64(&self) -> String {
        encode_base64(&self.data)
    }

    /// Convenience lossy text view, mostly useful in tests and logs.
    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }
}

/// HUD fields consumed by cast.lua.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CastHudState {
    pub playing: bool,
    pub elapsed: f64,
    pub duration: f64,
    pub speed: f64,
    pub idle_limit: Option<f64>,
    pub markers_count: usize,
    pub width: u16,
    pub height: u16,
    pub clipped: bool,
}

#[derive(Debug, Clone)]
struct StoredEvent {
    time: f64,
    output: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Keyframe {
    event_index: usize,
    time: f64,
    state: Vec<u8>,
}

/// Streaming asciinema v2 player with periodic vt100 keyframes.
pub struct CastPlayer {
    header: CastHeader,
    events: Vec<StoredEvent>,
    keyframes: Vec<Keyframe>,
    markers: Vec<CastMarker>,
    resizes: Vec<(f64, u16, u16)>,
    duration: f64,
    clipped: bool,
    elapsed: f64,
    next_event_index: usize,
    playing: bool,
    speed: f64,
    /// Optional asciinema-style idle limit; None disables gap compression.
    pub idle_time_limit: Option<f64>,
    marker_index: Option<usize>,
    restart_pending: bool,
}

impl CastPlayer {
    /// Loads and validates a .cast v2 file.
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let meta = std::fs::metadata(path)
            .with_context(|| format!("failed to stat cast file {}", path.display()))?;
        if meta.len() > MAX_CAST_FILE_BYTES {
            bail!(
                "cast file {} is {} bytes, above the {} byte limit",
                path.display(),
                meta.len(),
                MAX_CAST_FILE_BYTES
            );
        }
        let file = File::open(path)
            .with_context(|| format!("failed to open cast file {}", path.display()))?;
        Self::from_reader(file)
            .with_context(|| format!("failed to load cast file {}", path.display()))
    }

    /// Alias for load, for callers that prefer open().
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::load(path)
    }

    /// Alias for load.
    pub fn new(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::load(path)
    }

    /// Parses an in-memory recording.
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        Self::from_reader(bytes)
    }

    /// Parses a recording from any reader, enforcing the same 64 MiB cap.
    pub fn from_reader<R: Read>(reader: R) -> anyhow::Result<Self> {
        Self::build(BufReader::new(reader))
    }

    fn build<R: std::io::BufRead>(reader: R) -> anyhow::Result<Self> {
        let mut reader = CastReader::new(reader, CastLimits::default())
            .context("invalid asciicast v2 recording")?;
        let header = reader.header().clone();
        if header.version != 2 {
            bail!("unsupported asciicast version {} (expected 2)", header.version);
        }

        let mut clipped = false;
        let mut width = header.width;
        let mut height = header.height;
        if width > MAX_CAST_WIDTH {
            width = MAX_CAST_WIDTH;
            clipped = true;
        }
        if height > MAX_CAST_HEIGHT {
            height = MAX_CAST_HEIGHT;
            clipped = true;
        }

        let mut parser = vt100::Parser::new(height, width, 0);
        let mut filter = AnsiFilter::new();
        let mut events: Vec<StoredEvent> = Vec::new();
        let mut keyframes: Vec<Keyframe> = vec![Keyframe {
            event_index: 0,
            time: 0.0,
            state: parser.screen().state_formatted(),
        }];
        let mut markers: Vec<CastMarker> = Vec::new();
        let mut resizes: Vec<(f64, u16, u16)> = vec![(0.0, width, height)];
        let mut last_time = 0.0f64;
        let mut last_keyframe_time = 0.0f64;
        let mut bytes_since_keyframe = 0usize;

        while let Some(event) = reader.next_event().context("invalid asciicast event")? {
            let time = event.time.max(last_time);
            last_time = time;
            let mut output = Vec::new();
            let mut force_keyframe = false;

            match event.kind {
                CastEventKind::Output => {
                    output = filter.push(event.data.as_bytes());
                    if output
                        .windows(TRUNCATED_MARKER.len())
                        .any(|window| window == TRUNCATED_MARKER.as_bytes())
                    {
                        clipped = true;
                    }
                    if !output.is_empty() {
                        parser.process(&output);
                        bytes_since_keyframe =
                            bytes_since_keyframe.saturating_add(output.len());
                    }
                }
                CastEventKind::Resize => {
                    if let Some((cols, rows)) = parse_resize(&event.data) {
                        if cols > MAX_CAST_WIDTH || rows > MAX_CAST_HEIGHT {
                            clipped = true;
                        }
                        width = cols.clamp(1, MAX_CAST_WIDTH);
                        height = rows.clamp(1, MAX_CAST_HEIGHT);
                        parser.set_size(height, width);
                        resizes.push((time, width, height));
                        force_keyframe = true;
                    }
                }
                CastEventKind::Marker => {
                    markers.push(CastMarker {
                        time,
                        label: event.data.clone(),
                    });
                }
                CastEventKind::Input => {}
            }

            events.push(StoredEvent { time, output });

            let due = force_keyframe
                || (time - last_keyframe_time) >= KEYFRAME_INTERVAL_SECS
                || bytes_since_keyframe >= KEYFRAME_OUTPUT_BYTES;
            if due {
                keyframes.push(Keyframe {
                    event_index: events.len(),
                    time,
                    state: parser.screen().state_formatted(),
                });
                last_keyframe_time = time;
                bytes_since_keyframe = 0;
            }
        }

        Ok(Self {
            header,
            events,
            keyframes,
            markers,
            resizes,
            duration: last_time,
            clipped,
            elapsed: 0.0,
            next_event_index: 0,
            playing: false,
            speed: 1.0,
            idle_time_limit: None,
            marker_index: None,
            restart_pending: false,
        })
    }

    pub fn header(&self) -> &CastHeader {
        &self.header
    }

    pub fn events_len(&self) -> usize {
        self.events.len()
    }

    pub fn keyframe_count(&self) -> usize {
        self.keyframes.len()
    }

    pub fn markers(&self) -> &[CastMarker] {
        &self.markers
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    pub fn elapsed(&self) -> f64 {
        self.elapsed
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn clipped(&self) -> bool {
        self.clipped
    }

    pub fn width(&self) -> u16 {
        self.size_at(self.elapsed).0
    }

    pub fn height(&self) -> u16 {
        self.size_at(self.elapsed).1
    }

    /// Starts (or resumes) playback. Playing from the end restarts at zero.
    pub fn play(&mut self) {
        if self.duration > 0.0 && self.elapsed >= self.duration - TIME_EPSILON {
            self.elapsed = 0.0;
            self.next_event_index = 0;
            self.restart_pending = true;
        }
        self.playing = true;
    }

    pub fn pause(&mut self) {
        self.playing = false;
    }

    /// Toggles playback and returns the new playing flag.
    pub fn toggle_pause(&mut self) -> bool {
        if self.playing {
            self.pause();
            false
        } else {
            self.play();
            true
        }
    }

    /// Sets the playback speed, clamped to 0.25..=16.0. Returns the value used.
    pub fn set_speed(&mut self, speed: f64) -> f64 {
        let speed = if speed.is_nan() {
            1.0
        } else {
            speed.clamp(0.25, 16.0)
        };
        self.speed = speed;
        speed
    }

    /// Limits idle gaps in the recording; None disables compression.
    pub fn set_idle_time_limit(&mut self, limit: Option<f64>) {
        self.idle_time_limit = limit.filter(|value| value.is_finite() && *value > 0.0);
    }

    pub fn idle_time_limit(&self) -> Option<f64> {
        self.idle_time_limit
    }

    /// Advances playback by dt seconds and returns the next frame, if any.
    pub fn tick(&mut self, dt_secs: f64) -> Option<CastFrame> {
        if !self.playing {
            return None;
        }

        let previous = self.elapsed;
        let next = self.advance_elapsed(dt_secs);
        let mut data = Vec::new();

        if self.restart_pending {
            data.extend_from_slice(b"\x1bc");
            self.restart_pending = false;
        }

        let mut index = self.next_event_index;
        while index < self.events.len()
            && self.events[index].time <= next + TIME_EPSILON
        {
            data.extend_from_slice(&self.events[index].output);
            index += 1;
        }
        self.next_event_index = index;
        self.elapsed = next;

        let ended = self.duration <= next + TIME_EPSILON;
        if ended {
            self.playing = false;
        }

        if data.is_empty() && (next - previous).abs() <= TIME_EPSILON && !ended {
            return None;
        }

        Some(CastFrame {
            data,
            elapsed: next,
            duration: self.duration,
            playing: self.playing,
        })
    }

    /// Seeks to an absolute recording position and returns a full redraw frame.
    ///
    /// The frame contains RIS, the nearest keyframe at or before the target and
    /// the sanitized deltas up to the target. Cost is bounded by the keyframe
    /// interval, not the recording length.
    pub fn seek(&mut self, target_secs: f64) -> CastFrame {
        let target = if target_secs.is_nan() {
            0.0
        } else {
            target_secs.clamp(0.0, self.duration)
        };

        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x1bc");

        let keyframe_position = self
            .keyframes
            .partition_point(|frame| frame.time <= target + TIME_EPSILON);
        let start_index = if keyframe_position == 0 {
            0
        } else {
            let frame = &self.keyframes[keyframe_position - 1];
            raw.extend_from_slice(&frame.state);
            frame.event_index
        };

        for event in &self.events[start_index..] {
            if event.time > target + TIME_EPSILON {
                break;
            }
            raw.extend_from_slice(&event.output);
        }

        let mut filter = AnsiFilter::new();
        let data = filter.push(&raw);

        self.elapsed = target;
        self.restart_pending = false;
        self.next_event_index = self
            .events
            .partition_point(|event| event.time <= target + TIME_EPSILON);

        CastFrame {
            data,
            elapsed: target,
            duration: self.duration,
            playing: self.playing,
        }
    }

    pub fn seek_relative(&mut self, delta_secs: f64) -> CastFrame {
        self.seek(self.elapsed + delta_secs)
    }

    pub fn seek_percent(&mut self, percent: u8) -> CastFrame {
        let percent = percent.min(100);
        self.seek(self.duration * f64::from(percent) / 100.0)
    }

    /// Seeks to the next marker, updating the marker cursor like cast.lua.
    pub fn next_marker(&mut self) -> Option<CastFrame> {
        if self.markers.is_empty() {
            return None;
        }
        let index = match self.marker_index {
            Some(index) => (index + 1).min(self.markers.len() - 1),
            None => self
                .markers
                .iter()
                .position(|marker| marker.time > self.elapsed + TIME_EPSILON)
                .unwrap_or(self.markers.len() - 1),
        };
        self.marker_index = Some(index);
        let time = self.markers[index].time;
        Some(self.seek(time))
    }

    /// Seeks to the previous marker, updating the marker cursor like cast.lua.
    pub fn prev_marker(&mut self) -> Option<CastFrame> {
        if self.markers.is_empty() {
            return None;
        }
        let index = match self.marker_index {
            Some(index) => index.saturating_sub(1),
            None => self
                .markers
                .iter()
                .rposition(|marker| marker.time < self.elapsed - TIME_EPSILON)
                .unwrap_or(self.markers.len() - 1),
        };
        self.marker_index = Some(index);
        let time = self.markers[index].time;
        Some(self.seek(time))
    }

    pub fn hud_state(&self) -> CastHudState {
        let (width, height) = self.size_at(self.elapsed);
        CastHudState {
            playing: self.playing,
            elapsed: self.elapsed,
            duration: self.duration,
            speed: self.speed,
            idle_limit: self.idle_time_limit,
            markers_count: self.markers.len(),
            width,
            height,
            clipped: self.clipped,
        }
    }

    fn size_at(&self, time: f64) -> (u16, u16) {
        let position = self
            .resizes
            .partition_point(|(resize_time, _, _)| *resize_time <= time + TIME_EPSILON);
        if position == 0 {
            let (_, width, height) = self.resizes[0];
            (width, height)
        } else {
            let (_, width, height) = self.resizes[position - 1];
            (width, height)
        }
    }

    fn advance_elapsed(&self, dt_secs: f64) -> f64 {
        if dt_secs.is_nan() || dt_secs <= 0.0 {
            return self.elapsed.min(self.duration);
        }
        if self.duration <= self.elapsed + TIME_EPSILON {
            return self.duration;
        }

        let wall = dt_secs * self.speed;
        if !wall.is_finite() {
            return self.duration;
        }

        let Some(limit) = self
            .idle_time_limit
            .filter(|value| value.is_finite() && *value > 0.0)
        else {
            return (self.elapsed + wall).min(self.duration);
        };

        let mut remaining = wall;
        let mut time = self.elapsed;
        let mut index = self.next_event_index;
        while remaining > 0.0 && time < self.duration - TIME_EPSILON {
            while index < self.events.len()
                && self.events[index].time <= time + TIME_EPSILON
            {
                index += 1;
            }
            let next_time = if index < self.events.len() {
                self.events[index].time
            } else {
                self.duration
            }
            .min(self.duration);
            if next_time <= time + TIME_EPSILON {
                break;
            }
            let cost = (next_time - time).min(limit);
            if cost <= TIME_EPSILON {
                time = next_time;
            } else if remaining >= cost {
                remaining -= cost;
                time = next_time;
            } else {
                time += remaining;
                remaining = 0.0;
            }
        }
        time.min(self.duration)
    }
}

/// Minimal independent standard padded base64 encoder.
pub fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let value = (first << 16) | (second << 8) | third;
        out.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((value >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(value & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cast_text(events: &[(f64, &str, &str)], width: u16, height: u16) -> String {
        let mut text = format!(
            "{{\"version\":2,\"width\":{},\"height\":{}}}\n",
            width, height
        );
        for (time, kind, data) in events {
            text.push_str(
                &serde_json::to_string(&(*time, *kind, *data)).expect("event json"),
            );
            text.push('\n');
        }
        text
    }

    fn player(events: &[(f64, &str, &str)], width: u16, height: u16) -> CastPlayer {
        let text = cast_text(events, width, height);
        CastPlayer::from_bytes(text.as_bytes()).expect("valid cast")
    }

    fn owned_cast_text(
        events: &[(f64, String, String)],
        width: u16,
        height: u16,
    ) -> String {
        let mut text = format!(
            "{{\"version\":2,\"width\":{},\"height\":{}}}\n",
            width, height
        );
        for (time, kind, data) in events {
            text.push_str(
                &serde_json::to_string(&(*time, kind.as_str(), data.as_str()))
                    .expect("event json"),
            );
            text.push('\n');
        }
        text
    }

    fn screen_after(frame: &CastFrame, width: u16, height: u16) -> String {
        let mut parser = vt100::Parser::new(height, width, 0);
        parser.process(&frame.data);
        parser.screen().contents()
    }

    #[test]
    fn loads_valid_cast_and_reports_hud() {
        let events = [
            (0.0, "o", "hello"),
            (1.0, "o", " world"),
            (2.0, "m", "chapter"),
            (3.0, "o", "!"),
        ];
        let mut player = player(&events, 80, 24);
        assert_eq!(player.header().version, 2);
        assert_eq!(player.duration(), 3.0);
        assert_eq!(player.events_len(), 4);
        assert_eq!(player.markers().len(), 1);
        assert_eq!(player.markers()[0].label, "chapter");

        let hud = player.hud_state();
        assert!(!hud.playing);
        assert_eq!(hud.elapsed, 0.0);
        assert_eq!(hud.duration, 3.0);
        assert_eq!(hud.speed, 1.0);
        assert_eq!(hud.idle_limit, None);
        assert_eq!(hud.markers_count, 1);
        assert_eq!(hud.width, 80);
        assert_eq!(hud.height, 24);
        assert!(!hud.clipped);

        player.play();
        assert!(player.hud_state().playing);
        player.pause();
        assert!(!player.hud_state().playing);
    }

    #[test]
    fn load_reads_from_disk() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("demo.cast");
        let text = cast_text(&[(0.0, "o", "disk")], 80, 24);
        std::fs::write(&path, text).expect("write cast");
        let player = CastPlayer::load(&path).expect("load cast");
        assert_eq!(player.duration(), 0.0);
        assert_eq!(player.width(), 80);
    }

    #[test]
    fn rejects_non_v2_and_clamps_oversized_headers() {
        assert!(
            CastPlayer::from_bytes(b"{\"version\":1,\"width\":80,\"height\":24}\n")
                .is_err()
        );
        let player = player(&[(0.0, "o", "x")], 800, 300);
        let hud = player.hud_state();
        assert_eq!(hud.width, MAX_CAST_WIDTH);
        assert_eq!(hud.height, MAX_CAST_HEIGHT);
        assert!(hud.clipped);
    }

    #[test]
    fn tick_advances_elapsed_and_emits_output() {
        let mut player = player(
            &[(0.0, "o", "A"), (1.0, "o", "B"), (2.0, "o", "C")],
            80,
            24,
        );
        player.play();

        let first = player.tick(0.5).expect("first frame");
        assert_eq!(first.data, b"A");
        assert!((first.elapsed - 0.5).abs() < 1e-9);
        assert!(first.playing);

        let second = player.tick(0.75).expect("second frame");
        assert_eq!(second.data, b"B");
        assert!((second.elapsed - 1.25).abs() < 1e-9);

        let last = player.tick(5.0).expect("final frame");
        assert_eq!(last.data, b"C");
        assert_eq!(last.elapsed, 2.0);
        assert!(!last.playing);
        assert!(player.tick(1.0).is_none());
    }

    #[test]
    fn tick_processes_events_at_time_zero() {
        let mut player = player(&[(0.0, "o", "zero")], 80, 24);
        player.play();
        let frame = player.tick(0.0).expect("zero-dt frame");
        assert_eq!(frame.data, b"zero");
        assert_eq!(frame.elapsed, 0.0);
    }

    #[test]
    fn pause_and_resume_hold_position() {
        let mut player = player(&[(0.0, "o", "A"), (10.0, "o", "B")], 80, 24);
        player.play();
        assert!(player.tick(1.0).is_some());
        player.pause();
        let before = player.hud_state().elapsed;
        assert!(player.tick(1.0).is_none());
        assert_eq!(player.hud_state().elapsed, before);
        assert!(player.toggle_pause());
        assert!(player.tick(1.0).is_some());
        assert!((player.hud_state().elapsed - 2.0).abs() < 1e-9);
    }

    #[test]
    fn speed_multiplier_and_clamping() {
        let mut player = player(&[(0.0, "o", "A"), (100.0, "o", "B")], 80, 24);
        player.play();
        player.set_speed(2.0);
        let frame = player.tick(1.0).expect("frame");
        assert!((frame.elapsed - 2.0).abs() < 1e-9);
        assert_eq!(player.set_speed(0.0), 0.25);
        assert_eq!(player.set_speed(100.0), 16.0);
        assert_eq!(player.set_speed(f64::NAN), 1.0);
    }

    #[test]
    fn seek_rebuilds_screen_from_nearest_keyframe() {
        let mut events: Vec<(f64, String, String)> = Vec::new();
        for second in 0..=20 {
            events.push((
                f64::from(second),
                "o".to_string(),
                format!("[{}]", second),
            ));
        }
        let text = owned_cast_text(&events, 80, 24);
        let mut player = CastPlayer::from_bytes(text.as_bytes()).expect("cast");
        assert!(player.keyframe_count() >= 4);

        let forward = player.seek(12.0);
        assert!(forward.data.starts_with(b"\x1bc"));
        assert_eq!(forward.elapsed, 12.0);
        let screen = screen_after(&forward, 80, 24);
        assert!(screen.contains("[12]"), "{screen}");
        assert!(!screen.contains("[13]"), "{screen}");

        player.play();
        let continued = player.tick(1.0).expect("continue after seek");
        assert_eq!(continued.elapsed, 13.0);
        assert_eq!(continued.data, b"[13]");
        player.pause();

        let backward = player.seek(2.0);
        let screen = screen_after(&backward, 80, 24);
        assert!(screen.contains("[2]"), "{screen}");
        assert!(!screen.contains("[3]"), "{screen}");
    }

    #[test]
    fn seek_relative_and_percent() {
        let mut player = player(&[(0.0, "o", "A"), (10.0, "o", "B")], 80, 24);
        player.seek(4.0);
        assert_eq!(player.hud_state().elapsed, 4.0);
        player.seek_relative(3.0);
        assert_eq!(player.hud_state().elapsed, 7.0);
        player.seek_percent(50);
        assert_eq!(player.hud_state().elapsed, 5.0);
        player.seek_percent(200);
        assert_eq!(player.hud_state().elapsed, 10.0);
        player.seek(-5.0);
        assert_eq!(player.hud_state().elapsed, 0.0);
    }

    #[test]
    fn marker_navigation_follows_playlist_order() {
        let mut player = player(
            &[
                (0.0, "o", "a"),
                (1.0, "m", "one"),
                (2.0, "o", "b"),
                (3.0, "m", "two"),
                (4.0, "o", "c"),
            ],
            80,
            24,
        );
        assert_eq!(player.markers().len(), 2);
        let first = player.next_marker().expect("first marker");
        assert_eq!(first.elapsed, 1.0);
        let second = player.next_marker().expect("second marker");
        assert_eq!(second.elapsed, 3.0);
        let back = player.prev_marker().expect("previous marker");
        assert_eq!(back.elapsed, 1.0);
    }

    #[test]
    fn hostile_cast_can_only_change_pixels() {
        let hostile = "safe\x1b]52;c;ZXZpbA==\x07after\x1b[?1000h\x1b[?2004h\x1b[6n\x1bPdcs\x1b\\tail";
        let mut player = player(&[(0.0, "o", hostile), (1.0, "o", "END")], 80, 24);
        player.play();

        let mut data = Vec::new();
        while let Some(frame) = player.tick(2.0) {
            data.extend_from_slice(&frame.data);
        }
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("safe"), "{text}");
        assert!(text.contains("after"), "{text}");
        assert!(text.contains("tail"), "{text}");
        assert!(text.contains("END"), "{text}");
        assert!(!text.contains("ZXZpbA"), "{text}");
        assert!(!text.contains("?1000h"), "{text}");
        assert!(!text.contains("?2004h"), "{text}");
        assert!(!text.contains("[6n"), "{text}");
        assert!(!text.contains("dcs"), "{text}");
    }

    #[test]
    fn seek_frame_is_also_sanitized() {
        let hostile = "safe\x1b]52;c;ZXZpbA==\x07after";
        let mut player = player(&[(0.0, "o", hostile)], 80, 24);
        let frame = player.seek(1.0);
        let text = frame.text_lossy();
        assert!(text.contains("safe"));
        assert!(text.contains("after"));
        assert!(!text.contains("ZXZpbA"));
    }

    #[test]
    fn resize_events_update_hud_size() {
        let mut player = player(
            &[
                (0.0, "o", "a"),
                (1.0, "r", "100x40"),
                (2.0, "o", "b"),
            ],
            80,
            24,
        );
        assert_eq!(player.seek(0.5).elapsed, 0.5);
        assert_eq!(player.hud_state().width, 80);
        assert_eq!(player.hud_state().height, 24);
        player.seek(1.5);
        assert_eq!(player.hud_state().width, 100);
        assert_eq!(player.hud_state().height, 40);
        assert!(!player.hud_state().clipped);
    }

    #[test]
    fn idle_limit_is_reported_and_compresses_gaps() {
        let mut player = player(&[(0.0, "o", "A"), (100.0, "o", "B")], 80, 24);
        player.set_idle_time_limit(Some(2.0));
        assert_eq!(player.hud_state().idle_limit, Some(2.0));
        player.play();
        let frame = player.tick(1.5).expect("frame");
        assert!(frame.elapsed <= 2.0, "{}", frame.elapsed);
        player.set_idle_time_limit(None);
        assert_eq!(player.hud_state().idle_limit, None);
    }

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
        assert_eq!(encode_base64(&[0, 255, 1]), "AP8B");
    }
}
