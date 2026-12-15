use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::WorkspaceGuard;

const BINARY_CHECK_BYTES: usize = 8192;
const RAW_SLICE_MAX_BYTES: usize = 256 * 1024;
const DEFAULT_MAX_LINE_CHARS: usize = 500;

#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// File path to read.
    pub path: String,
    /// 1-based starting line number (default 1).
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub offset: Option<usize>,
    /// Maximum number of lines to return (1..=2000, default 200).
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 2000))]
    pub limit: Option<usize>,
    /// Maximum characters per line before truncating with '... (+N chars)' (40..=10000, default 500).
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 40, max = 10000))]
    pub max_line_chars: Option<usize>,
}

pub fn run_read(guard: &WorkspaceGuard, args: ReadArgs) -> anyhow::Result<String> {
    let resolved = guard.resolve_existing(&args.path)?;
    guard.check_not_secret(&resolved, &args.path)?;
    let rel = guard.display_rel(&resolved);
    let meta = std::fs::metadata(&resolved)
        .with_context(|| format!("failed to stat file: {}", resolved.display()))?;
    if meta.is_dir() {
        bail!("path is a directory (use ls instead): {rel}");
    }
    let file_size = meta.len();

    let mut file = File::open(&resolved).with_context(|| format!("failed to open file: {rel}"))?;
    ensure_not_binary(&mut file, &rel, file_size)?;

    let offset = args.offset.unwrap_or(1).max(1);
    let limit = args.limit.unwrap_or(200).clamp(1, 2000);
    let max_line_chars = args
        .max_line_chars
        .unwrap_or(DEFAULT_MAX_LINE_CHARS)
        .clamp(40, 10_000);
    let read_max_bytes = super::tool_output_limits().read_max_bytes;

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut hasher = crate::tools::ContentHasher::new();
    let mut has_utf8_bom = false;
    let mut has_crlf = false;
    let mut has_bare_lf = false;
    let mut last_raw_byte: Option<u8> = None;
    let mut total_lines: usize = 0;
    let mut selected: Vec<(usize, String)> = Vec::new();
    let mut used_bytes: usize = 0;
    let mut byte_capped = false;

    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("failed while reading {rel}"))?;
        if n == 0 {
            break;
        }
        total_lines += 1;
        last_raw_byte = buf.last().copied();
        hasher.update(&buf);

        let line_str = std::str::from_utf8(&buf).map_err(|_| {
            anyhow::anyhow!(
                "cannot read non-UTF-8 file `{rel}` (encoding: invalid UTF-8 / likely Latin-1 or single-byte, size: {file_size} bytes)"
            )
        })?;
        if line_str.ends_with("\r\n") {
            has_crlf = true;
        } else if line_str.ends_with('\n') {
            has_bare_lf = true;
        }
        let display_str = if total_lines == 1 {
            if let Some(stripped) = line_str.strip_prefix('\u{FEFF}') {
                has_utf8_bom = true;
                stripped
            } else {
                line_str
            }
        } else {
            line_str
        };
        let trimmed = trim_line_ending(display_str);

        if total_lines >= offset && selected.len() < limit && !byte_capped {
            let line_body = truncate_line_chars(trimmed, max_line_chars);
            let formatted = format!("{:>5} | {}", total_lines, line_body);
            let add_len = formatted.len() + usize::from(!selected.is_empty());
            if used_bytes + add_len <= read_max_bytes {
                used_bytes += add_len;
                selected.push((total_lines, formatted));
            } else if selected.is_empty() {
                let truncated_line = truncate_utf8_to(&formatted, read_max_bytes);
                selected.push((total_lines, format!("{truncated_line}...")));
                byte_capped = true;
            } else {
                byte_capped = true;
            }
        }
    }

    let hash = hasher.finish();

    if total_lines == 0 {
        return Ok(format!("[{rel} | empty file (0 lines) | hash={hash}]"));
    }

    if offset > total_lines {
        return Ok(format!(
            "[{rel} | lines 0 of {total_lines} | hash={hash}] (offset {offset} is past end of file; valid range: 1..={total_lines}, try offset <= {total_lines})"
        ));
    }

    let eol_marker = if has_crlf && !has_bare_lf {
        Some("CRLF")
    } else if has_crlf && has_bare_lf {
        Some("mixed")
    } else {
        None
    };
    let no_trailing_newline = last_raw_byte != Some(b'\n');

    let start = selected.first().map(|(n, _)| *n).unwrap_or(offset);
    let end = selected.last().map(|(n, _)| *n).unwrap_or(offset);

    let mut header_parts: Vec<String> = vec![rel.clone()];
    if has_utf8_bom {
        header_parts.push("UTF-8 BOM".to_string());
    }
    if let Some(eol) = eol_marker {
        header_parts.push(eol.to_string());
    }
    header_parts.push(format!("lines {start}-{end} of {total_lines}"));
    if no_trailing_newline {
        header_parts.push("no trailing newline".to_string());
    }
    header_parts.push(format!("hash={hash}"));

    let mut out = format!("[{}]\n", header_parts.join(" | "));
    for (idx, (_, line)) in selected.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }

    if end < total_lines {
        let reason = if byte_capped {
            read_cap_reason(read_max_bytes)
        } else {
            "limit reached".to_string()
        };
        out.push_str(&format!(
            "\n... ({} more lines; {reason})",
            total_lines - end
        ));
    }

    Ok(out)
}

pub fn read_raw_slice(
    guard: &WorkspaceGuard,
    path: &str,
    line: Option<usize>,
    limit: Option<usize>,
) -> anyhow::Result<String> {
    let resolved = guard.resolve_existing(path)?;
    let rel = guard.display_rel(&resolved);
    let meta = std::fs::metadata(&resolved)
        .with_context(|| format!("failed to stat file: {}", resolved.display()))?;
    if meta.is_dir() {
        bail!("path is a directory: {rel}");
    }
    let file_size = meta.len();

    let mut file = File::open(&resolved).with_context(|| format!("failed to open file: {rel}"))?;
    ensure_not_binary(&mut file, &rel, file_size)?;

    let start_line = line.unwrap_or(1).max(1);
    let max_lines = limit.unwrap_or(usize::MAX);
    if max_lines == 0 {
        return Ok(String::new());
    }

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut line_no: usize = 0;
    let mut taken: usize = 0;
    let mut out = String::new();

    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("failed while reading {rel}"))?;
        if n == 0 {
            break;
        }
        line_no += 1;
        if line_no < start_line {
            continue;
        }
        if taken >= max_lines {
            break;
        }

        let s = std::str::from_utf8(&buf).map_err(|_| {
            anyhow::anyhow!(
                "cannot read non-UTF-8 file `{rel}` (encoding: invalid UTF-8 / likely Latin-1 or single-byte, size: {file_size} bytes)"
            )
        })?;

        if out.len() + s.len() > RAW_SLICE_MAX_BYTES {
            let remaining = RAW_SLICE_MAX_BYTES.saturating_sub(out.len());
            out.push_str(truncate_utf8_to(s, remaining));
            break;
        }

        out.push_str(s);
        taken += 1;
        if out.len() >= RAW_SLICE_MAX_BYTES {
            break;
        }
    }

    Ok(out)
}

fn ensure_not_binary(file: &mut File, rel: &str, file_size: u64) -> anyhow::Result<()> {
    let mut sample = [0u8; BINARY_CHECK_BYTES];
    let mut total = 0;
    while total < BINARY_CHECK_BYTES {
        let n = file
            .read(&mut sample[total..])
            .with_context(|| format!("failed to read {rel}"))?;
        if n == 0 {
            break;
        }
        total += n;
    }
    let prefix = &sample[..total];

    // Check BOMs before NUL-byte detection because UTF-16/UTF-32 ASCII text contains 0x00 bytes.
    if let Some(encoding) = detect_bom_encoding(prefix) {
        bail!("cannot read non-UTF-8 file `{rel}` (encoding: {encoding}, size: {file_size} bytes)");
    }

    if prefix.contains(&0u8) {
        bail!("cannot read binary file `{rel}` (contains NUL bytes, size: {file_size} bytes)");
    }

    file.seek(SeekFrom::Start(0))
        .with_context(|| format!("failed to rewind file: {rel}"))?;
    Ok(())
}

fn detect_bom_encoding(prefix: &[u8]) -> Option<&'static str> {
    if prefix.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        Some("UTF-32 BE")
    } else if prefix.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        Some("UTF-32 LE")
    } else if prefix.starts_with(&[0xFE, 0xFF]) {
        Some("UTF-16 BE")
    } else if prefix.starts_with(&[0xFF, 0xFE]) {
        Some("UTF-16 LE")
    } else {
        None
    }
}

fn trim_line_ending(s: &str) -> &str {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s)
}

fn truncate_line_chars(s: &str, max_chars: usize) -> Cow<'_, str> {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => {
            let extra = s[byte_idx..].chars().count();
            Cow::Owned(format!("{}... (+{extra} chars)", &s[..byte_idx]))
        }
        None => Cow::Borrowed(s),
    }
}

fn read_cap_reason(max_bytes: usize) -> String {
    if max_bytes > 0 && max_bytes % 1024 == 0 {
        format!("{} KiB output cap reached", max_bytes / 1024)
    } else {
        format!("{max_bytes} byte output cap reached")
    }
}

fn truncate_utf8_to(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_numbered_and_raw_slice() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "one\ntwo\nthree\nfour\n").unwrap();

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_read(
            &guard,
            ReadArgs {
                path: "sample.txt".into(),
                offset: Some(2),
                limit: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.starts_with("[sample.txt | lines 2-3 of 4 | hash="));
        let expected_hash = crate::tools::content_hash(b"one\ntwo\nthree\nfour\n");
        assert!(out.contains(&format!("| hash={expected_hash}]")));
        assert!(out.contains("    2 | two\n    3 | three"));
        assert!(out.contains("1 more lines"));

        let raw = read_raw_slice(&guard, "sample.txt", Some(2), Some(2)).unwrap();
        assert_eq!(raw, "two\nthree\n");
    }

    #[test]
    fn read_reports_crlf_mixed_hash_and_offset_past_eof_hint() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crlf.txt"), "a\r\nb\r\nc\r\n").unwrap();
        std::fs::write(dir.path().join("mixed.txt"), "a\r\nb\nc\n").unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let crlf_out = run_read(
            &guard,
            ReadArgs {
                path: "crlf.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let crlf_hash = crate::tools::content_hash(b"a\r\nb\r\nc\r\n");
        assert!(crlf_out.starts_with(&format!(
            "[crlf.txt | CRLF | lines 1-3 of 3 | hash={crlf_hash}]"
        )));

        let mixed_out = run_read(
            &guard,
            ReadArgs {
                path: "mixed.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let mixed_hash = crate::tools::content_hash(b"a\r\nb\nc\n");
        assert!(mixed_out.starts_with(&format!(
            "[mixed.txt | mixed | lines 1-3 of 3 | hash={mixed_hash}]"
        )));

        let eof_out = run_read(
            &guard,
            ReadArgs {
                path: "crlf.txt".into(),
                offset: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            eof_out,
            format!(
                "[crlf.txt | lines 0 of 3 | hash={crlf_hash}] (offset 10 is past end of file; valid range: 1..=3, try offset <= 3)"
            )
        );

        let empty_out = run_read(
            &guard,
            ReadArgs {
                path: "empty.txt".into(),
                offset: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        let empty_hash = crate::tools::content_hash(b"");
        assert_eq!(
            empty_out,
            format!("[empty.txt | empty file (0 lines) | hash={empty_hash}]")
        );
    }

    #[test]
    fn read_truncates_long_lines_at_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}é{}", "a".repeat(45), "b".repeat(20));
        std::fs::write(dir.path().join("min.js"), long).unwrap();
        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let out = run_read(
            &guard,
            ReadArgs {
                path: "min.js".into(),
                max_line_chars: Some(46),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.contains(&format!("{}é... (+20 chars)", "a".repeat(45))));
    }

    #[test]
    fn read_rejects_binary_and_non_utf8_with_encoding_and_size() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"abc\0def").unwrap();
        std::fs::write(
            dir.path().join("utf16le.txt"),
            [0xFF, 0xFE, b'h', 0x00, b'i', 0x00],
        )
        .unwrap();
        std::fs::write(
            dir.path().join("utf16be.txt"),
            [0xFE, 0xFF, 0x00, b'h', 0x00, b'i'],
        )
        .unwrap();
        std::fs::write(dir.path().join("latin1.txt"), b"caf\xe9\n").unwrap();

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let bin_err = run_read(
            &guard,
            ReadArgs {
                path: "bin.dat".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(bin_err.contains("contains NUL bytes"));
        assert!(bin_err.contains("size: 7 bytes"));

        let le_err = run_read(
            &guard,
            ReadArgs {
                path: "utf16le.txt".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(le_err.contains("UTF-16 LE"));
        assert!(le_err.contains("size: 6 bytes"));

        let be_err = run_read(
            &guard,
            ReadArgs {
                path: "utf16be.txt".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(be_err.contains("UTF-16 BE"));
        assert!(be_err.contains("size: 6 bytes"));

        let latin_err = run_read(
            &guard,
            ReadArgs {
                path: "latin1.txt".into(),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(latin_err.contains("invalid UTF-8"));
        assert!(latin_err.contains("size: 5 bytes"));

        assert!(read_raw_slice(&guard, "bin.dat", None, None).is_err());
    }

    #[test]
    fn read_detects_utf8_bom_and_missing_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let bom_bytes = b"\xEF\xBB\xBFfirst\nsecond\n";
        std::fs::write(dir.path().join("bom.txt"), bom_bytes).unwrap();
        std::fs::write(dir.path().join("no_nl.txt"), b"alpha\nbeta").unwrap();
        std::fs::write(
            dir.path().join("bom_crlf_no_nl.txt"),
            b"\xEF\xBB\xBFone\r\ntwo",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(dir.path().to_path_buf(), false).unwrap();

        let bom_out = run_read(
            &guard,
            ReadArgs {
                path: "bom.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let bom_hash = crate::tools::content_hash(bom_bytes);
        assert!(bom_out.starts_with(&format!(
            "[bom.txt | UTF-8 BOM | lines 1-2 of 2 | hash={bom_hash}]\n"
        )));
        assert!(bom_out.contains("    1 | first\n    2 | second"));
        assert!(!bom_out.contains('\u{FEFF}'));

        let no_nl_out = run_read(
            &guard,
            ReadArgs {
                path: "no_nl.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let no_nl_hash = crate::tools::content_hash(b"alpha\nbeta");
        assert!(no_nl_out.starts_with(&format!(
            "[no_nl.txt | lines 1-2 of 2 | no trailing newline | hash={no_nl_hash}]\n"
        )));

        let combo_bytes = b"\xEF\xBB\xBFone\r\ntwo";
        let combo_out = run_read(
            &guard,
            ReadArgs {
                path: "bom_crlf_no_nl.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let combo_hash = crate::tools::content_hash(combo_bytes);
        assert!(combo_out.starts_with(&format!(
            "[bom_crlf_no_nl.txt | UTF-8 BOM | CRLF | lines 1-2 of 2 | no trailing newline | hash={combo_hash}]\n"
        )));
        assert!(combo_out.contains("    1 | one\n    2 | two"));
        assert!(!combo_out.contains('\u{FEFF}'));
    }
}
