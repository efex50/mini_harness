//! Stateful escape-sequence sanitizer for terminal and asciinema byte streams.
//!
//! The filter keeps parser state across push() calls so escape sequences split
//! arbitrarily over chunk boundaries are handled correctly. Only visible text,
//! a few safe C0 controls and a strict allowlist of CSI/DEC sequences are
//! emitted. OSC, DCS, APC, PM, SOS, mouse/paste enables and terminal queries
//! are dropped.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const ST_C1: u8 = 0x9c;
const MAX_CSI_BYTES: usize = 256;
const MAX_UTF8_BYTES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIgnore,
    Charset,
    Csi,
    CsiIgnore,
    Osc,
    OscEscape,
    Str,
    StrEscape,
}

/// Streaming ANSI sanitizer.
///
/// Feed raw terminal bytes with AnsiFilter::push and forward the returned
/// bytes. Calling AnsiFilter::reset drops any partially buffered sequence.
#[derive(Debug, Clone)]
pub struct AnsiFilter {
    state: State,
    charset_intro: u8,
    csi: Vec<u8>,
    utf8: Vec<u8>,
}

impl Default for AnsiFilter {
    fn default() -> Self {
        Self {
            state: State::Ground,
            charset_intro: b'(',
            csi: Vec::new(),
            utf8: Vec::new(),
        }
    }
}

impl AnsiFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops any in-flight escape or UTF-8 sequence and returns to ground state.
    pub fn reset(&mut self) {
        self.state = State::Ground;
        self.charset_intro = b'(';
        self.csi.clear();
        self.utf8.clear();
    }

    /// Consumes one chunk and returns the bytes that are safe to forward.
    pub fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &byte in input {
            self.step(byte, &mut out);
        }
        out
    }

    fn step(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => self.step_ground(byte, out),
            State::Escape => self.step_escape(byte, out),
            State::EscapeIgnore => {
                if byte == ESC {
                    self.state = State::Escape;
                } else if (0x30..=0x7e).contains(&byte) {
                    self.state = State::Ground;
                }
            }
            State::Charset => {
                if byte == ESC {
                    self.state = State::Escape;
                } else {
                    if (0x20..=0x7e).contains(&byte) {
                        out.push(ESC);
                        out.push(self.charset_intro);
                        out.push(byte);
                    }
                    self.state = State::Ground;
                }
            }
            State::Csi => self.step_csi(byte, out),
            State::CsiIgnore => {
                if byte == ESC {
                    self.state = State::Escape;
                } else if (0x40..=0x7e).contains(&byte) {
                    self.state = State::Ground;
                }
            }
            State::Osc => match byte {
                BEL | ST_C1 => self.state = State::Ground,
                ESC => self.state = State::OscEscape,
                _ => {}
            },
            State::OscEscape => match byte {
                b'\\' => self.state = State::Ground,
                ESC => {}
                _ => self.state = State::Osc,
            },
            State::Str => match byte {
                ST_C1 => self.state = State::Ground,
                ESC => self.state = State::StrEscape,
                _ => {}
            },
            State::StrEscape => match byte {
                b'\\' => self.state = State::Ground,
                ESC => {}
                _ => self.state = State::Str,
            },
        }
    }

    fn step_ground(&mut self, byte: u8, out: &mut Vec<u8>) {
        if byte < 0x80 {
            if !self.utf8.is_empty() {
                self.utf8.clear();
            }
            match byte {
                ESC => self.state = State::Escape,
                0x08 | 0x09 | 0x0a | 0x0d => out.push(byte),
                0x00..=0x1f | 0x7f => {}
                _ => out.push(byte),
            }
            return;
        }

        // Bare C1 introducers are only possible when no UTF-8 character is in
        // flight (continuation bytes are handled by the UTF-8 buffer below).
        if self.utf8.is_empty() {
            match byte {
                0x9b => {
                    self.csi.clear();
                    self.state = State::Csi;
                    return;
                }
                0x9d => {
                    self.state = State::Osc;
                    return;
                }
                0x90 | 0x98 | 0x9e | 0x9f => {
                    self.state = State::Str;
                    return;
                }
                0x80..=0x9f => return,
                _ => {}
            }
        }

        self.utf8.push(byte);
        match std::str::from_utf8(&self.utf8) {
            Ok(text) => {
                for ch in text.chars() {
                    let cp = ch as u32;
                    if !(0x80..=0x9f).contains(&cp) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                self.utf8.clear();
            }
            Err(err) => {
                if err.error_len().is_some() || self.utf8.len() > MAX_UTF8_BYTES {
                    self.utf8.clear();
                }
            }
        }
    }

    fn step_escape(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            b'[' => {
                self.csi.clear();
                self.state = State::Csi;
            }
            b']' => self.state = State::Osc,
            b'P' | b'_' | b'^' | b'X' => self.state = State::Str,
            b'(' | b')' => {
                self.charset_intro = byte;
                self.state = State::Charset;
            }
            b'7' | b'8' | b'D' | b'E' | b'M' | b'c' => {
                out.push(ESC);
                out.push(byte);
                self.state = State::Ground;
            }
            ESC => {}
            0x20..=0x2f => self.state = State::EscapeIgnore,
            _ => self.state = State::Ground,
        }
    }

    fn step_csi(&mut self, byte: u8, out: &mut Vec<u8>) {
        if byte == ESC {
            self.csi.clear();
            self.state = State::Escape;
            return;
        }
        if (0x20..=0x3f).contains(&byte) {
            if self.csi.len() >= MAX_CSI_BYTES {
                self.csi.clear();
                self.state = State::CsiIgnore;
            } else {
                self.csi.push(byte);
            }
            return;
        }
        if (0x40..=0x7e).contains(&byte) {
            if csi_allowed(&self.csi, byte) {
                out.push(ESC);
                out.push(b'[');
                out.extend_from_slice(&self.csi);
                out.push(byte);
            }
            self.csi.clear();
            self.state = State::Ground;
            return;
        }
        // Controls and raw high bytes cancel the sequence.
        self.csi.clear();
        self.state = State::Ground;
    }
}

fn csi_allowed(params: &[u8], final_byte: u8) -> bool {
    if params.iter().any(|b| (0x20..=0x2f).contains(b)) {
        return false;
    }
    if final_byte == b'n' || final_byte == b'c' {
        return false;
    }

    let mut rest = params;
    let mut private = false;
    if let Some((&first, tail)) = params.split_first() {
        match first {
            b'?' => {
                private = true;
                rest = tail;
            }
            b'<' | b'>' | b'=' => return false,
            0x30..=0x39 | b';' | b':' => {}
            _ => return false,
        }
    }

    if private {
        if final_byte != b'h' && final_byte != b'l' {
            return false;
        }
        if rest.is_empty() {
            return false;
        }
        let mut any = false;
        for part in rest.split(|&b| b == b';' || b == b':') {
            if part.is_empty() || !part.iter().all(u8::is_ascii_digit) {
                return false;
            }
            let mut value: u32 = 0;
            for &digit in part {
                value = value
                    .saturating_mul(10)
                    .saturating_add(u32::from(digit - b'0'));
            }
            if !matches!(value, 7 | 25 | 47 | 1049) {
                return false;
            }
            any = true;
        }
        return any;
    }

    if rest
        .iter()
        .any(|&b| !(b.is_ascii_digit() || b == b';' || b == b':'))
    {
        return false;
    }
    matches!(
        final_byte,
        b'A' | b'B'
            | b'C'
            | b'D'
            | b'E'
            | b'F'
            | b'G'
            | b'H'
            | b'I'
            | b'J'
            | b'K'
            | b'L'
            | b'M'
            | b'P'
            | b'S'
            | b'T'
            | b'X'
            | b'Z'
            | b'@'
            | b'\x60'
            | b'a'
            | b'd'
            | b'e'
            | b'f'
            | b'g'
            | b'm'
            | b'r'
            | b's'
            | b'u'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<u8> {
        let mut filter = AnsiFilter::new();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&filter.push(chunk));
        }
        out
    }

    fn run_one(input: &[u8]) -> Vec<u8> {
        run(&[input])
    }

    #[test]
    fn preserves_sgr_cursor_erase_and_scroll_sequences() {
        let input =
            b"\x1b[1;31mred\x1b[0m\x1b[2J\x1b[H\x1b[5;10H\x1b[3K\x1b[1;24r\x1b[S\x1b[2L\x1b[3@";
        assert_eq!(run_one(input), input);
    }

    #[test]
    fn allows_safe_dec_modes_and_charset_designators() {
        let input = b"\x1b[?25h\x1b[?25l\x1b[?1049h\x1b[?1049l\x1b[?47h\x1b[?7h\x1b(B\x1b)0";
        assert_eq!(run_one(input), input);
    }

    #[test]
    fn drops_mouse_paste_and_unknown_private_modes() {
        let input = b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[?1h\x1b[?12h";
        assert_eq!(run_one(input), b"");
    }

    #[test]
    fn drops_terminal_queries() {
        assert_eq!(run_one(b"a\x1b[6nb\x1b[0nc\x1b[cd\x1b[>0ce"), b"abcde");
        assert_eq!(run_one(b"a\x1b[?25$pb"), b"ab");
        assert_eq!(run_one(b"a\x1b[!pb"), b"ab");
    }

    #[test]
    fn drops_osc_including_osc52_split_across_chunks() {
        let chunks: &[&[u8]] = &[b"\x1b", b"]52;c;", b"ZXZpbA==", b"\x07", b"safe"];
        assert_eq!(run(chunks), b"safe");
        assert_eq!(run_one(b"a\x1b]0;title\x1b\\b"), b"ab");
        assert_eq!(
            run_one(b"a\x1b]8;;https://example\x1b\\link\x1b]8;;\x1b\\b"),
            b"alinkb"
        );
    }

    #[test]
    fn drops_dcs_apc_pm_and_sos() {
        assert_eq!(run_one(b"a\x1bP1;2|x\x1b\\b"), b"ab");
        assert_eq!(run_one(b"a\x1b_apc\x1b\\b"), b"ab");
        assert_eq!(run_one(b"a\x1b^pm\x1b\\b"), b"ab");
        assert_eq!(run_one(b"a\x1bXsos\x1b\\b"), b"ab");
        assert_eq!(run_one(b"a\x1bP$qm\x1b\\b"), b"ab");
    }

    #[test]
    fn drops_when_string_is_unterminated() {
        assert_eq!(run_one(b"abc\x1b]52;c;evil"), b"abc");
        assert_eq!(run_one(b"abc\x1bPdcs evil"), b"abc");
    }

    #[test]
    fn keeps_only_safe_c0_controls() {
        assert_eq!(
            run_one(b"a\x07b\x00c\x08d\te\nf\rg\x7f"),
            b"abc\x08d\te\nf\rg"
        );
    }

    #[test]
    fn preserves_utf8_split_at_every_boundary() {
        let text = "héllo🦀";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            assert_eq!(
                run(&[&bytes[..split], &bytes[split..]]),
                bytes,
                "split {split}"
            );
        }
        let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(run(&chunks), bytes);
    }

    #[test]
    fn drops_invalid_utf8_and_control_codepoints() {
        assert_eq!(run_one(b"a\xffb"), b"ab");
        assert_eq!(run_one(b"a\xc0\xafb"), b"ab");
        assert_eq!(run_one("a\u{80}b".as_bytes()), b"ab");
        assert_eq!(run_one("a\u{9b}b".as_bytes()), b"ab");
    }

    #[test]
    fn drops_unknown_single_char_escapes_but_keeps_safe_ones() {
        assert_eq!(run_one(b"a\x1bZb\x1b=c\x1b#8d"), b"abcd");
        assert_eq!(
            run_one(b"a\x1b7b\x1b8c\x1bDd\x1bEe\x1bMf\x1bcg"),
            b"a\x1b7b\x1b8c\x1bDd\x1bEe\x1bMf\x1bcg"
        );
    }

    #[test]
    fn converts_bare_c1_introducers() {
        assert_eq!(run_one(b"\x9b31mX"), b"\x1b[31mX");
        assert_eq!(run_one(b"a\x9d52;c;evil\x07b"), b"ab");
        assert_eq!(run_one(b"a\x90dcs\x1b\\b"), b"ab");
        assert_eq!(run_one(b"a\x9fapc\x1b\\b"), b"ab");
    }

    #[test]
    fn drops_overlong_csi_instead_of_leaking_parameters() {
        let mut input = b"\x1b[".to_vec();
        input.extend(std::iter::repeat_n(b'1', MAX_CSI_BYTES + 10));
        input.push(b'm');
        input.extend_from_slice(b"after");
        assert_eq!(run_one(&input), b"after");
    }

    #[test]
    fn reset_discards_partial_state() {
        let mut filter = AnsiFilter::new();
        assert_eq!(filter.push(b"\x1b]52;c;evil"), b"");
        filter.reset();
        assert_eq!(filter.push(b"ok"), b"ok");
    }

    #[test]
    fn hostile_corpus_is_split_invariant() {
        let hostile = b"hi\x1b]52;c;ZXZ=\x07\x1b]0;title\x1b\\A\x1bPdcs\x1b\\B\x1b_apc\x1b\\C\x1b^pm\x1b\\D\x1bXsos\x1b\\E\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[6n\x1b[cF\x1b[31mred\x1b[0m\x1b[?25l\x1b[?1049h\x1b[2J\x1b[5;10H\x1b(0Z";
        let expected = b"hiABCDEF\x1b[31mred\x1b[0m\x1b[?25l\x1b[?1049h\x1b[2J\x1b[5;10H\x1b(0Z";
        assert_eq!(run_one(hostile), expected);
        for split in 0..=hostile.len() {
            assert_eq!(
                run(&[&hostile[..split], &hostile[split..]]),
                expected,
                "split {split}"
            );
        }
        let chunks: Vec<&[u8]> = hostile.chunks(1).collect();
        assert_eq!(run(&chunks), expected);
    }
}
