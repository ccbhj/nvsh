use crate::types::{AnsiColor, AnsiSpan, OutputLine};

/// Transition of the terminal alternate screen buffer detected from DECSET/DECRST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltScreenEvent {
    Enter,
    Leave,
}

/// Result produced by feeding a byte slice into [`AnsiParser`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedChunk {
    pub completed_lines: Vec<OutputLine>,
    pub partial_line: Option<OutputLine>,
    pub alt_screen: Option<AltScreenEvent>,
    pub clear_screen: bool,
    pub rewind_lines: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SgrState {
    fg: Option<AnsiColor>,
    bg: Option<AnsiColor>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    reverse: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct EffectiveStyle {
    fg: Option<AnsiColor>,
    bg: Option<AnsiColor>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
}

impl EffectiveStyle {
    fn is_default(self) -> bool {
        self.fg.is_none()
            && self.bg.is_none()
            && !self.bold
            && !self.dim
            && !self.italic
            && !self.underline
            && !self.strikethrough
    }
}

impl SgrState {
    fn effective(self) -> EffectiveStyle {
        let (fg, bg) = if self.reverse {
            (
                Some(self.bg.unwrap_or(AnsiColor::Indexed(0))),
                Some(self.fg.unwrap_or(AnsiColor::Indexed(7))),
            )
        } else {
            (self.fg, self.bg)
        };
        EffectiveStyle {
            fg,
            bg,
            bold: self.bold,
            dim: self.dim,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StyledChar {
    ch: char,
    style: EffectiveStyle,
}

struct PerformerState {
    sgr: SgrState,
    line: Vec<StyledChar>,
    cursor: usize,
    completed_lines: Vec<OutputLine>,
    alt_screen: Option<AltScreenEvent>,
    in_alt_screen: bool,
    clear_screen: bool,
    rewind_lines: usize,
    at_home: bool,
}

impl PerformerState {
    fn new() -> Self {
        Self {
            sgr: SgrState::default(),
            line: Vec::new(),
            cursor: 0,
            completed_lines: Vec::new(),
            alt_screen: None,
            in_alt_screen: false,
            clear_screen: false,
            rewind_lines: 0,
            at_home: false,
        }
    }

    fn push_char(&mut self, ch: char) {
        let cell = StyledChar {
            ch,
            style: self.sgr.effective(),
        };
        if self.cursor < self.line.len() {
            self.line[self.cursor] = cell;
        } else {
            while self.line.len() < self.cursor {
                self.line.push(StyledChar {
                    ch: ' ',
                    style: EffectiveStyle::default(),
                });
            }
            self.line.push(cell);
        }
        self.cursor += 1;
    }

    fn build_output_line(cells: &[StyledChar]) -> OutputLine {
        let mut text = String::with_capacity(cells.len());
        let mut spans: Vec<AnsiSpan> = Vec::new();
        let mut active: Option<(usize, EffectiveStyle)> = None;

        for cell in cells {
            let start = text.len();
            text.push(cell.ch);
            let end = text.len();

            match active {
                Some((span_start, style)) if style == cell.style => {
                    let _ = (span_start, end);
                }
                Some((span_start, style)) => {
                    if !style.is_default() {
                        spans.push(AnsiSpan {
                            start_col: span_start,
                            end_col: start,
                            fg: style.fg,
                            bg: style.bg,
                            bold: style.bold,
                            dim: style.dim,
                            italic: style.italic,
                            underline: style.underline,
                            strikethrough: style.strikethrough,
                        });
                    }
                    active = if cell.style.is_default() {
                        None
                    } else {
                        Some((start, cell.style))
                    };
                }
                None => {
                    if !cell.style.is_default() {
                        active = Some((start, cell.style));
                    }
                }
            }
        }

        if let Some((span_start, style)) = active
            && !style.is_default()
        {
            spans.push(AnsiSpan {
                start_col: span_start,
                end_col: text.len(),
                fg: style.fg,
                bg: style.bg,
                bold: style.bold,
                dim: style.dim,
                italic: style.italic,
                underline: style.underline,
                strikethrough: style.strikethrough,
            });
        }

        OutputLine { text, spans }
    }

    fn commit_line(&mut self) {
        let line = Self::build_output_line(&self.line);
        self.completed_lines.push(line);
        self.line.clear();
        self.cursor = 0;
    }

    fn apply_sgr(&mut self, params: &vte::Params) {
        let mut iter = params.iter().peekable();
        if iter.peek().is_none() {
            self.sgr = SgrState::default();
            return;
        }

        while let Some(sub) = iter.next() {
            let code = sub[0];
            match code {
                0 => self.sgr = SgrState::default(),
                1 => self.sgr.bold = true,
                2 => self.sgr.dim = true,
                3 => self.sgr.italic = true,
                4 => self.sgr.underline = true,
                7 => self.sgr.reverse = true,
                9 => self.sgr.strikethrough = true,
                22 => {
                    self.sgr.bold = false;
                    self.sgr.dim = false;
                }
                23 => self.sgr.italic = false,
                24 => self.sgr.underline = false,
                27 => self.sgr.reverse = false,
                29 => self.sgr.strikethrough = false,
                30..=37 => self.sgr.fg = Some(AnsiColor::Indexed((code - 30) as u8)),
                38 => {
                    if let Some(color) = parse_extended_color(sub, &mut iter) {
                        self.sgr.fg = Some(color);
                    }
                }
                39 => self.sgr.fg = None,
                40..=47 => self.sgr.bg = Some(AnsiColor::Indexed((code - 40) as u8)),
                48 => {
                    if let Some(color) = parse_extended_color(sub, &mut iter) {
                        self.sgr.bg = Some(color);
                    }
                }
                49 => self.sgr.bg = None,
                90..=97 => self.sgr.fg = Some(AnsiColor::Indexed(8 + (code - 90) as u8)),
                100..=107 => self.sgr.bg = Some(AnsiColor::Indexed(8 + (code - 100) as u8)),
                _ => {}
            }
        }
    }
}

fn parse_extended_color<'a>(
    sub: &[u16],
    iter: &mut std::iter::Peekable<impl Iterator<Item = &'a [u16]>>,
) -> Option<AnsiColor> {
    // Colon-separated form: 38:5:n or 38:2:r:g:b or 38:2::r:g:b
    if sub.len() >= 3 {
        match sub[1] {
            5 => return Some(indexed_color(sub[2].min(255) as u8)),
            2 => {
                let offset = if sub.len() >= 6 { 3 } else { 2 };
                if sub.len() >= offset + 3 {
                    return Some(AnsiColor::Rgb(
                        sub[offset].min(255) as u8,
                        sub[offset + 1].min(255) as u8,
                        sub[offset + 2].min(255) as u8,
                    ));
                }
            }
            _ => return None,
        }
    }

    // Semicolon-separated form: 38;5;n or 38;2;r;g;b
    let mode = iter.next()?[0];
    match mode {
        5 => {
            let idx = iter.next()?[0].min(255) as u8;
            Some(indexed_color(idx))
        }
        2 => {
            let r = iter.next()?[0].min(255) as u8;
            let g = iter.next()?[0].min(255) as u8;
            let b = iter.next()?[0].min(255) as u8;
            Some(AnsiColor::Rgb(r, g, b))
        }
        _ => None,
    }
}

impl vte::Perform for PerformerState {
    fn print(&mut self, c: char) {
        self.at_home = false;
        self.push_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => {
                self.at_home = false;
                self.commit_line();
            }
            b'\r' => self.cursor = 0,
            b'\t' => {
                self.at_home = false;
                self.push_char('\t');
            }
            0x08 => self.cursor = self.cursor.saturating_sub(1),
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore {
            return;
        }
        match (intermediates, action) {
            (b"", 'm') => self.apply_sgr(params),
            (b"", 'A') | (b"", 'F') if !self.in_alt_screen => {
                let raw = params.iter().next().map_or(1, |s| if s[0] == 0 { 1 } else { s[0] as usize });
                let n = raw.min(64);
                self.line.clear();
                self.cursor = 0;
                let popped = n.min(self.completed_lines.len());
                let new_len = self.completed_lines.len() - popped;
                self.completed_lines.truncate(new_len);
                let rem = n - popped;
                self.rewind_lines = self.rewind_lines.saturating_add(rem).min(64);
            }
            (b"", 'K') => {
                let mode = params.iter().next().map_or(0, |s| s[0]);
                match mode {
                    0 => self.line.truncate(self.cursor),
                    1 => {
                        let end = self.cursor.min(self.line.len());
                        for cell in &mut self.line[..end] {
                            cell.ch = ' ';
                            cell.style = EffectiveStyle::default();
                        }
                    }
                    2 => {
                        self.line.clear();
                        self.cursor = 0;
                    }
                    _ => {}
                }
            }
            (b"", 'H') | (b"", 'f') => {
                let mut iter = params.iter();
                let row = iter.next().map_or(1, |s| if s[0] == 0 { 1 } else { s[0] });
                let col = iter.next().map_or(1, |s| if s[0] == 0 { 1 } else { s[0] });
                self.at_home = row == 1 && col == 1;
            }
            (b"", 'J') => {
                let mut saw_param = false;
                for sub in params.iter() {
                    saw_param = true;
                    if matches!(sub[0], 2 | 3) || (sub[0] == 0 && self.at_home) {
                        self.clear_screen = true;
                        self.line.clear();
                        self.cursor = 0;
                        self.at_home = false;
                    }
                }
                if !saw_param && self.at_home {
                    self.clear_screen = true;
                    self.line.clear();
                    self.cursor = 0;
                    self.at_home = false;
                }
            }
            (b"?", 'h') | (b"?", 'l') => {
                let event = if action == 'h' {
                    AltScreenEvent::Enter
                } else {
                    AltScreenEvent::Leave
                };
                for sub in params.iter() {
                    if matches!(sub[0], 47 | 1047 | 1049) {
                        self.alt_screen = Some(event);
                        self.in_alt_screen = event == AltScreenEvent::Enter;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Return the length (`0..=3`) of any trailing valid incomplete UTF-8 byte sequence at the end of
/// `bytes`. Complete codepoints and definitively invalid byte sequences return `0`.
fn trailing_incomplete_utf8_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let max_tail = len.min(3);
    for tail_len in 1..=max_tail {
        let start = len - tail_len;
        if (bytes[start] & 0xC0) == 0x80 {
            continue;
        }
        return match std::str::from_utf8(&bytes[start..]) {
            Err(err) if err.valid_up_to() == 0 && err.error_len().is_none() => tail_len,
            _ => 0,
        };
    }
    0
}

/// Streaming ANSI SGR and control-sequence parser backed by `vte::Parser`.
pub struct AnsiParser {
    parser: vte::Parser,
    state: PerformerState,
    /// Trailing incomplete valid UTF-8 prefix (`0..=3` bytes) held across `feed` calls so
    /// `vte 0.15.0`'s `advance_partial_utf8` is never fed a split valid UTF-8 codepoint.
    pending_utf8: [u8; 3],
    pending_utf8_len: usize,
}

impl Default for AnsiParser {
    fn default() -> Self {
        Self::new()
    }
}

impl AnsiParser {
    pub fn new() -> Self {
        Self {
            parser: vte::Parser::new(),
            state: PerformerState::new(),
            pending_utf8: [0; 3],
            pending_utf8_len: 0,
        }
    }

    fn advance_buffered(&mut self, data: &[u8]) {
        let tail_len = trailing_incomplete_utf8_len(data);
        let feed_len = data.len() - tail_len;
        if feed_len > 0 {
            self.parser.advance(&mut self.state, &data[..feed_len]);
        }
        if tail_len > 0 {
            self.pending_utf8[..tail_len].copy_from_slice(&data[feed_len..]);
            self.pending_utf8_len = tail_len;
        }
    }

    /// Feed raw PTY output bytes and return completed lines, current partial line, and alt-screen transitions.
    pub fn feed(&mut self, bytes: &[u8]) -> ParsedChunk {
        if !bytes.is_empty() {
            if self.pending_utf8_len == 0 {
                self.advance_buffered(bytes);
            } else {
                let mut combined = Vec::with_capacity(self.pending_utf8_len + bytes.len());
                combined.extend_from_slice(&self.pending_utf8[..self.pending_utf8_len]);
                combined.extend_from_slice(bytes);
                self.pending_utf8_len = 0;
                self.advance_buffered(&combined);
            }
        }

        let completed_lines = std::mem::take(&mut self.state.completed_lines);
        let alt_screen = self.state.alt_screen.take();
        let clear_screen = std::mem::take(&mut self.state.clear_screen);
        let rewind_lines = std::mem::take(&mut self.state.rewind_lines);
        let partial_line = if self.state.line.is_empty() {
            None
        } else {
            Some(PerformerState::build_output_line(&self.state.line))
        };

        ParsedChunk {
            completed_lines,
            partial_line,
            alt_screen,
            clear_screen,
            rewind_lines,
        }
    }

    /// Flush and consume any remaining buffered partial line that has not been terminated by `\n`.
    pub fn flush_partial(&mut self) -> Option<OutputLine> {
        if self.state.line.is_empty() {
            return None;
        }
        let line = PerformerState::build_output_line(&self.state.line);
        self.state.line.clear();
        self.state.cursor = 0;
        Some(line)
    }

    /// Discard buffered partial line and SGR state (used when leaving Passthrough TUI mode).
    pub fn discard_partial(&mut self) {
        self.state.line.clear();
        self.state.cursor = 0;
        self.state.sgr = SgrState::default();
        self.state.at_home = false;
        if self.pending_utf8_len > 0 {
            self.pending_utf8_len = 0;
            // Clear any paired `vte::Parser::partial_utf8` (e.g. after consecutive truncated lead
            // bytes like `[0xC2, 0xC3]`) without disturbing active CSI/ESC states.
            struct NoopPerformer;
            impl vte::Perform for NoopPerformer {}
            self.parser.advance(&mut NoopPerformer, &[0xFF]);
        }
    }
}

/// Map 8-bit xterm-256 index (`0..=255`) to theme-relative `AnsiColor::Indexed(0..=15)` or
/// explicit `AnsiColor::Rgb` for the 6x6x6 cube (`16..=231`) and grayscale ramp (`232..=255`).
pub(crate) fn indexed_color(idx: u8) -> AnsiColor {
    match idx {
        0..=15 => AnsiColor::Indexed(idx),
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let scale = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            AnsiColor::Rgb(scale(r), scale(g), scale(b))
        }
        232..=255 => {
            let gray = 8 + (idx - 232) * 10;
            AnsiColor::Rgb(gray, gray, gray)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_16_256_and_24bit_sgr_spans() {
        let mut parser = AnsiParser::new();
        let input = concat!(
            "\x1b[1;31mboldred\x1b[22;38;5;196m256\x1b[38;2;12;34;56mrgb\x1b[0m plain\n",
            "\x1b[3;4;94;102mbright\x1b[23;24;39;49mend\n",
        );
        let chunk = parser.feed(input.as_bytes());
        assert_eq!(chunk.completed_lines.len(), 2);

        let l0 = &chunk.completed_lines[0];
        assert_eq!(l0.text, "boldred256rgb plain");
        assert_eq!(
            l0.spans,
            vec![
                AnsiSpan {
                    start_col: 0,
                    end_col: 7,
                    fg: Some(AnsiColor::Indexed(1)),
                    bg: None,
                    bold: true,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 7,
                    end_col: 10,
                    fg: Some(AnsiColor::Rgb(255, 0, 0)),
                    bg: None,
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 10,
                    end_col: 13,
                    fg: Some(AnsiColor::Rgb(12, 34, 56)),
                    bg: None,
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
            ]
        );

        let l1 = &chunk.completed_lines[1];
        assert_eq!(l1.text, "brightend");
        assert_eq!(
            l1.spans,
            vec![AnsiSpan {
                start_col: 0,
                end_col: 6,
                fg: Some(AnsiColor::Indexed(12)),
                bg: Some(AnsiColor::Indexed(10)),
                bold: false,
                dim: false,
                italic: true,
                underline: true,
                strikethrough: false,
            }]
        );
    }

    #[test]
    fn preserves_ansi16_indices_for_standard_bright_extended_and_reverse() {
        let mut parser = AnsiParser::new();
        let chunk = parser.feed(
            b"\x1b[1;34mblue\x1b[22;38;5;4midx4\x1b[38:5:12midx12\x1b[39;7mrev\x1b[0m\n",
        );
        assert_eq!(chunk.completed_lines.len(), 1);
        let l = &chunk.completed_lines[0];
        assert_eq!(l.text, "blueidx4idx12rev");
        assert_eq!(
            l.spans,
            vec![
                AnsiSpan {
                    start_col: 0,
                    end_col: 4,
                    fg: Some(AnsiColor::Indexed(4)),
                    bg: None,
                    bold: true,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 4,
                    end_col: 8,
                    fg: Some(AnsiColor::Indexed(4)),
                    bg: None,
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 8,
                    end_col: 13,
                    fg: Some(AnsiColor::Indexed(12)),
                    bg: None,
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 13,
                    end_col: 16,
                    fg: Some(AnsiColor::Indexed(0)),
                    bg: Some(AnsiColor::Indexed(7)),
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
            ]
        );
    }

    #[test]
    fn parses_dim_and_strikethrough_sgr_attributes() {
        let mut parser = AnsiParser::new();
        let chunk = parser.feed(b"\x1b[2mdim\x1b[9mboth\x1b[22monly_strike\x1b[29mplain\n");
        assert_eq!(chunk.completed_lines.len(), 1);
        let l = &chunk.completed_lines[0];
        assert_eq!(l.text, "dimbothonly_strikeplain");
        assert_eq!(
            l.spans,
            vec![
                AnsiSpan {
                    start_col: 0,
                    end_col: 3,
                    fg: None,
                    bg: None,
                    bold: false,
                    dim: true,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 3,
                    end_col: 7,
                    fg: None,
                    bg: None,
                    bold: false,
                    dim: true,
                    italic: false,
                    underline: false,
                    strikethrough: true,
                },
                AnsiSpan {
                    start_col: 7,
                    end_col: 18,
                    fg: None,
                    bg: None,
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: true,
                },
            ]
        );
    }

    #[test]
    fn handles_cr_overwrite_and_flush_partial() {
        let mut parser = AnsiParser::new();
        let c1 = parser.feed(b"10%\r50%\r\x1b[K100%");
        assert!(c1.completed_lines.is_empty());
        assert_eq!(c1.partial_line.as_ref().unwrap().text, "100%");

        let c2 = parser.feed(b"\nnext");
        assert_eq!(c2.completed_lines.len(), 1);
        assert_eq!(c2.completed_lines[0].text, "100%");
        assert_eq!(c2.partial_line.as_ref().unwrap().text, "next");

        let flushed = parser.flush_partial().unwrap();
        assert_eq!(flushed.text, "next");
        assert!(parser.flush_partial().is_none());
    }

    #[test]
    fn handles_split_utf8_and_ansi_across_chunks() {
        let mut parser = AnsiParser::new();
        let full = "\x1b[32m你好\x1b[0m\n".as_bytes();
        // Split inside the ESC sequence and inside a multi-byte UTF-8 character.
        let mut lines = Vec::new();
        for &byte in full {
            let chunk = parser.feed(&[byte]);
            lines.extend(chunk.completed_lines);
        }
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "你好");
        assert_eq!(
            lines[0].spans,
            vec![AnsiSpan {
                start_col: 0,
                end_col: "你好".len(),
                fg: Some(AnsiColor::Indexed(2)),
                bg: None,
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                strikethrough: false,
            }]
        );
    }

    #[test]
    fn detects_decset_alt_screen_1049_and_47() {
        let mut parser = AnsiParser::new();
        let enter = parser.feed(b"\x1b[?1049h");
        assert_eq!(enter.alt_screen, Some(AltScreenEvent::Enter));

        let leave = parser.feed(b"\x1b[?1049l");
        assert_eq!(leave.alt_screen, Some(AltScreenEvent::Leave));

        let enter_47 = parser.feed(b"\x1b[?47h");
        assert_eq!(enter_47.alt_screen, Some(AltScreenEvent::Enter));
        let leave_47 = parser.feed(b"\x1b[?47l");
        assert_eq!(leave_47.alt_screen, Some(AltScreenEvent::Leave));
    }

    #[test]
    fn detects_csi_clear_screen_without_garbage_text() {
        let mut parser = AnsiParser::new();

        let clear_2j = parser.feed(b"\x1b[H\x1b[2J");
        assert!(clear_2j.clear_screen);
        assert!(clear_2j.completed_lines.is_empty());
        assert!(clear_2j.partial_line.is_none());

        let clear_3j = parser.feed(b"\x1b[3J");
        assert!(clear_3j.clear_screen);
        assert!(clear_3j.completed_lines.is_empty());
        assert!(clear_3j.partial_line.is_none());

        // tmux / screen `clear` emits CSI H + CSI J (home cursor + erase to end of display).
        let clear_hj = parser.feed(b"\x1b[H\x1b[J");
        assert!(clear_hj.clear_screen);
        assert!(clear_hj.completed_lines.is_empty());

        let clear_11h_0j = parser.feed(b"\x1b[1;1H\x1b[0J");
        assert!(clear_11h_0j.clear_screen);

        // Erase to end of display (CSI J / CSI 0 J) without cursor-home should not trigger full clear_screen.
        let erase_0j = parser.feed(b"\x1b[0Jhello\n");
        assert!(!erase_0j.clear_screen);
        assert_eq!(erase_0j.completed_lines.len(), 1);
        assert_eq!(erase_0j.completed_lines[0].text, "hello");
    }

    fn parse_with_cuts(bytes: &[u8], cuts: &[usize]) -> Vec<OutputLine> {
        let mut parser = AnsiParser::new();
        let mut lines = Vec::new();
        let mut start = 0;
        for &cut in cuts {
            let chunk = parser.feed(&bytes[start..cut]);
            lines.extend(chunk.completed_lines);
            start = cut;
        }
        let tail = parser.feed(&bytes[start..]);
        lines.extend(tail.completed_lines);
        if let Some(partial) = parser.flush_partial() {
            lines.push(partial);
        }
        lines
    }

    fn assert_all_splits_match_single_chunk(bytes: &[u8]) -> Vec<OutputLine> {
        let single = parse_with_cuts(bytes, &[]);
        for cut in 1..bytes.len() {
            let split = parse_with_cuts(bytes, &[cut]);
            assert_eq!(
                single, split,
                "2-chunk split at byte {cut} of {bytes:?} diverged from single-chunk feed"
            );
        }
        let byte_cuts: Vec<usize> = (1..bytes.len()).collect();
        let by_byte = parse_with_cuts(bytes, &byte_cuts);
        assert_eq!(
            single, by_byte,
            "1-byte chunking of {bytes:?} diverged from single-chunk feed"
        );
        single
    }

    #[test]
    fn split_multibyte_utf8_preserves_following_ascii_and_multibyte_chars() {
        // Exact proptest repro for vte 0.15.0 advance_partial_utf8 dropping 'e' when
        // [0xC3, 0xA9, b'e', 0xCC, 0x81] ("ée\u{0301}") is split after byte 0.
        let repro = [195u8, 169, 101, 204, 129];
        let lines = assert_all_splits_match_single_chunk(&repro);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "ée\u{0301}");

        // 2-byte, ASCII, 3-byte, and 4-byte UTF-8 across every split point.
        let mixed = "éA你好🚀\n".as_bytes();
        let lines = assert_all_splits_match_single_chunk(mixed);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "éA你好🚀");
    }

    #[test]
    fn split_utf8_c1_control_matches_single_chunk() {
        // Exact proptest repro: [0xC2, 0x80, 0, 0] ("\u{80}\0\0") split at byte 1.
        let c1_repro = [194u8, 128, 0, 0];
        let lines = assert_all_splits_match_single_chunk(&c1_repro);
        assert!(lines.is_empty());

        let c1_then_text = b"\xC2\x80ok\n";
        let lines = assert_all_splits_match_single_chunk(c1_then_text);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "ok");
    }

    #[test]
    fn split_invalid_utf8_and_escape_boundaries_match_single_chunk() {
        let cases: &[&[u8]] = &[
            b"\xC3\x1b[31mred\n",
            b"\xE2\x80\x1b[32mgreen\n",
            b"\xC2\xC3\xA9ok\n",
            b"\xF0\x9F\x9A\xC3\xA9ok\n",
            b"\xE0\x80ok\n",
            b"\x1bPq\xE2\x9C\xA0ok\n",
            b"\xC2\xC3",
        ];
        for &case in cases {
            let _ = assert_all_splits_match_single_chunk(case);
        }
    }

    #[test]
    fn discard_partial_clears_pending_utf8_state() {
        let mut parser = AnsiParser::new();
        let _ = parser.feed(&[0xC2, 0xC3]);
        parser.discard_partial();
        let chunk = parser.feed(&[0xA9, b'x', b'\n']);
        assert_eq!(chunk.completed_lines.len(), 1);
        assert_eq!(chunk.completed_lines[0].text, "\u{FFFD}x");
    }

    #[test]
    fn csi_cursor_up_rewinds_completed_lines_and_emits_remaining_rewind() {
        let mut parser = AnsiParser::new();
        let c1 = parser.feed(b"line1\nline2\n\x1b[2Anew1\nnew2\n");
        assert_eq!(c1.rewind_lines, 0);
        let texts: Vec<&str> = c1.completed_lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["new1", "new2"]);

        let c2 = parser.feed(b"\x1b[2Aover1\nover2\n");
        assert_eq!(c2.rewind_lines, 2);
        let texts2: Vec<&str> = c2.completed_lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts2, vec!["over1", "over2"]);
    }
}
