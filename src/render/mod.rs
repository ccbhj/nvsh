use std::io::Write;

use anyhow::Result;
use crossterm::cursor::{Hide, MoveTo, SetCursorStyle, Show};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
};

use crate::nvim::grid::{CompositedScreen, CursorShape};
use crate::shell::pty::PassthroughGrid;
use crate::types::AnsiColor;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderCell {
    ch: String,
    fg: Option<AnsiColor>,
    bg: Option<AnsiColor>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    reverse: bool,
}

impl Default for RenderCell {
    fn default() -> Self {
        Self {
            ch: " ".to_string(),
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            reverse: false,
        }
    }
}

fn is_pua_icon(s: &str) -> bool {
    matches!(
        s.chars().next(),
        Some('\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}')
    )
}

fn to_crossterm_color(color: Option<AnsiColor>) -> Color {
    match color {
        None => Color::Reset,
        Some(AnsiColor::Indexed(idx)) => Color::AnsiValue(idx),
        Some(AnsiColor::Rgb(r, g, b)) => Color::Rgb { r, g, b },
    }
}

/// Diff-based terminal renderer supporting both Neovim `ext_linegrid` and PTY passthrough grids.
#[derive(Debug, Default)]
pub struct TerminalRenderer {
    prev_rows: usize,
    prev_cols: usize,
    prev_cells: Vec<RenderCell>,
    invalidated: bool,
}

impl TerminalRenderer {
    pub fn new() -> Self {
        Self {
            prev_rows: 0,
            prev_cols: 0,
            prev_cells: Vec::new(),
            invalidated: true,
        }
    }

    /// Force a full screen redraw on the next render pass.
    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    /// Render a composited Neovim `ext_linegrid` frame.
    pub fn render_nvim(&mut self, out: &mut impl Write, screen: &CompositedScreen) -> Result<()> {
        let cells: Vec<RenderCell> = screen
            .cells
            .iter()
            .map(|c| RenderCell {
                ch: c.ch.clone(),
                fg: c.fg.map(|(r, g, b)| AnsiColor::Rgb(r, g, b)),
                bg: c.bg.map(|(r, g, b)| AnsiColor::Rgb(r, g, b)),
                bold: c.bold,
                dim: c.dim,
                italic: c.italic,
                underline: c.underline,
                strikethrough: c.strikethrough,
                reverse: c.reverse,
            })
            .collect();
        self.render_cells(out, screen.rows, screen.cols, cells, screen.cursor)
    }

    /// Render a Passthrough `alacritty_terminal` PTY frame.
    pub fn render_passthrough(&mut self, out: &mut impl Write, grid: &PassthroughGrid) -> Result<()> {
        let rows = grid.rows as usize;
        let cols = grid.cols as usize;
        let cells: Vec<RenderCell> = grid
            .cells
            .iter()
            .map(|c| RenderCell {
                ch: c.ch.clone(),
                fg: c.fg,
                bg: c.bg,
                bold: c.bold,
                dim: c.dim,
                italic: c.italic,
                underline: c.underline,
                strikethrough: c.strikethrough,
                reverse: c.reverse,
            })
            .collect();
        let (cr, cc, visible) = grid.cursor;
        let cursor = visible.then_some((cr, cc, CursorShape::Block));
        self.render_cells(out, rows, cols, cells, cursor)
    }

    fn render_cells(
        &mut self,
        out: &mut impl Write,
        rows: usize,
        cols: usize,
        cells: Vec<RenderCell>,
        cursor: Option<(u16, u16, CursorShape)>,
    ) -> Result<()> {
        if rows == 0 || cols == 0 || cells.len() != rows * cols {
            return Ok(());
        }

        let full_redraw =
            self.invalidated || self.prev_rows != rows || self.prev_cols != cols || self.prev_cells.len() != cells.len();

        queue!(out, BeginSynchronizedUpdate, Hide)?;
        if full_redraw {
            queue!(out, ResetColor, Clear(ClearType::All))?;
        }

        let mut active_fg: Option<Option<AnsiColor>> = None;
        let mut active_bg: Option<Option<AnsiColor>> = None;
        let mut active_bold = false;
        let mut active_dim = false;
        let mut active_italic = false;
        let mut active_underline = false;
        let mut active_strikethrough = false;
        let mut active_reverse = false;
        let mut expected_cursor: Option<(usize, usize)> = None;

        for r in 0..rows {
            for c in 0..cols {
                let idx = r * cols + c;
                let cell = &cells[idx];
                if !full_redraw && self.prev_cells[idx] == *cell {
                    // Re-emit a Nerd Font PUA icon when its trailing space changes on a diff frame so
                    // updating col+1 does not clip the icon's overflowing right half. Also re-emit a
                    // wide CJK/emoji lead cell when its trailing spacer changes (e.g. overlay close).
                    let protect_pua_neighbor = is_pua_icon(&cell.ch)
                        && c + 1 < cols
                        && cells[idx + 1].ch == " "
                        && self.prev_cells[idx + 1] != cells[idx + 1];
                    let protect_wide_spacer = c + 1 < cols
                        && cells[idx + 1].ch.is_empty()
                        && self.prev_cells[idx + 1] != cells[idx + 1];
                    if !protect_pua_neighbor && !protect_wide_spacer {
                        continue;
                    }
                }
                // Trailing spacer cell of a double-width character: do not overwrite the wide glyph.
                if cell.ch.is_empty() {
                    continue;
                }

                if expected_cursor != Some((r, c)) {
                    queue!(out, MoveTo(c as u16, r as u16))?;
                }

                if active_reverse != cell.reverse
                    || active_bold != cell.bold
                    || active_dim != cell.dim
                    || active_italic != cell.italic
                    || active_underline != cell.underline
                    || active_strikethrough != cell.strikethrough
                {
                    queue!(out, SetAttribute(Attribute::Reset))?;
                    active_fg = None;
                    active_bg = None;
                    if cell.bold {
                        queue!(out, SetAttribute(Attribute::Bold))?;
                    }
                    if cell.dim {
                        queue!(out, SetAttribute(Attribute::Dim))?;
                    }
                    if cell.italic {
                        queue!(out, SetAttribute(Attribute::Italic))?;
                    }
                    if cell.underline {
                        queue!(out, SetAttribute(Attribute::Underlined))?;
                    }
                    if cell.strikethrough {
                        queue!(out, SetAttribute(Attribute::CrossedOut))?;
                    }
                    if cell.reverse {
                        queue!(out, SetAttribute(Attribute::Reverse))?;
                    }
                    active_bold = cell.bold;
                    active_dim = cell.dim;
                    active_italic = cell.italic;
                    active_underline = cell.underline;
                    active_strikethrough = cell.strikethrough;
                    active_reverse = cell.reverse;
                }

                if active_fg != Some(cell.fg) {
                    queue!(out, SetForegroundColor(to_crossterm_color(cell.fg)))?;
                    active_fg = Some(cell.fg);
                }
                if active_bg != Some(cell.bg) {
                    queue!(out, SetBackgroundColor(to_crossterm_color(cell.bg)))?;
                    active_bg = Some(cell.bg);
                }

                out.write_all(cell.ch.as_bytes())?;
                // Track next column when cell advances by 1; wide glyphs advance by 2.
                let next_is_spacer = c + 1 < cols && cells[idx + 1].ch.is_empty();
                let advance = if next_is_spacer { 2 } else { 1 };
                expected_cursor = Some((r, c + advance));
            }
        }

        queue!(out, ResetColor, SetAttribute(Attribute::Reset))?;

        match cursor {
            Some((row, col, shape)) => {
                let style = match shape {
                    CursorShape::Block => SetCursorStyle::SteadyBlock,
                    CursorShape::Vertical => SetCursorStyle::SteadyBar,
                    CursorShape::Horizontal => SetCursorStyle::SteadyUnderScore,
                };
                queue!(out, style, MoveTo(col, row), Show)?;
            }
            None => {
                queue!(out, Hide)?;
            }
        }

        queue!(out, EndSynchronizedUpdate)?;
        out.flush()?;

        self.prev_rows = rows;
        self.prev_cols = cols;
        self.prev_cells = cells;
        self.invalidated = false;

        Ok(())
    }
}

/// Encode text as an OSC 52 clipboard-write escape sequence (`\x1b]52;c;<base64>\x07`).
pub fn encode_osc52(text: &str) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut b64 = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    format!("\x1b]52;c;{b64}\x07")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvim::grid::ScreenCell;
    use crate::shell::pty::PtySession;
    use crate::types::TermSize;

    #[test]
    fn renders_diff_frames_without_panic() {
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();
        let mut screen = CompositedScreen {
            rows: 2,
            cols: 4,
            cells: vec![
                ScreenCell {
                    ch: "a".to_string(),
                    fg: Some((255, 255, 255)),
                    bg: Some((0, 0, 0)),
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                    reverse: false,
                };
                8
            ],
            cursor: Some((0, 1, CursorShape::Vertical)),
        };

        renderer.render_nvim(&mut out, &screen).unwrap();
        let first_len = out.len();
        assert!(first_len > 0);

        // Identical frame emits far fewer bytes (no Clear::All, no cell writes).
        out.clear();
        renderer.render_nvim(&mut out, &screen).unwrap();
        let noop_len = out.len();
        assert!(noop_len < first_len);

        // Mutating one cell emits only minimal diff.
        screen.cells[0].ch = "b".to_string();
        out.clear();
        renderer.render_nvim(&mut out, &screen).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains('b'));
    }

    #[test]
    fn render_passthrough_preserves_wide_glyphs_and_combining_clusters() {
        let mut pty = PtySession::new(TermSize { rows: 2, cols: 26 }).unwrap();
        pty.feed_terminal(
            "中文A\r\n🚀B \u{2764}\u{fe0f} e\u{0301} \u{1f44d}\u{1f3fd}Y \u{1f469}\u{200d}\u{1f4bb}X"
                .as_bytes(),
        );

        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let text = String::from_utf8(out).expect("valid UTF-8");

        assert!(
            text.contains("中文A"),
            "expected contiguous CJK + ASCII without spacer overwrite, got: {text:?}"
        );
        assert!(
            !text.contains("中 文") && !text.contains("文 A"),
            "wide spacer must not emit a space over CJK right half: {text:?}"
        );
        assert!(
            text.contains("🚀B"),
            "expected contiguous wide emoji + ASCII without spacer overwrite, got: {text:?}"
        );
        assert!(
            !text.contains("🚀 B"),
            "wide spacer must not emit a space over emoji right half: {text:?}"
        );
        assert!(
            text.contains("\u{2764}\u{fe0f}"),
            "expected VS16 combining codepoint preserved: {text:?}"
        );
        assert!(
            text.contains("e\u{0301}"),
            "expected combining acute accent preserved: {text:?}"
        );
        assert!(
            text.contains("\u{1f44d}\u{1f3fd}Y"),
            "expected skin-tone modifier sequence preserved without spacer overwrite: {text:?}"
        );
        assert!(
            text.contains("\u{1f469}\u{200d}\u{1f4bb}X"),
            "expected ZWJ sequence preserved without spacer overwrite: {text:?}"
        );
    }

    #[test]
    fn render_passthrough_wide_char_diff_transitions() {
        let mut pty = PtySession::new(TermSize { rows: 2, cols: 8 }).unwrap();
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();

        // Frame 1: "ab" at (0, 0..=1)
        pty.feed_terminal(b"ab");
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();

        // Frame 2: overwrite (0, 0..=1) with wide char "中" + spacer "" and write "X" at col 2.
        pty.feed_terminal("\x1b[1;1H中X".as_bytes());
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame2 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(
            frame2.contains("中X"),
            "frame 2 should write wide glyph and advance cursor by 2 to X without spacer write: {frame2:?}"
        );
        assert!(
            !frame2.contains("中 X"),
            "frame 2 must not overwrite wide glyph right half with space: {frame2:?}"
        );

        // Frame 3: identical grid -> both wide char and spacer skipped.
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame3 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(!frame3.contains("中") && !frame3.contains('X'));
        assert!(!frame3.contains("\x1b[2J") && !frame3.contains("\x1b[38;2;") && !frame3.contains("\x1b[38;5;"));

        // Frame 4: change only col 0 from "中" to "文"; spacer "" at col 1 stays unchanged.
        pty.feed_terminal("\x1b[1;1H文".as_bytes());
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame4 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(frame4.contains("文"), "frame 4 should draw new wide glyph: {frame4:?}");
        assert!(
            !frame4.contains("文 ") && !frame4.contains('X'),
            "frame 4 should not write a spacer space or redraw unchanged X: {frame4:?}"
        );

        // Frame 5: overwrite col 0 with narrow "a"; col 1 transitions "" -> " " clearing right half.
        pty.feed_terminal(b"\x1b[1;1Ha");
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame5 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(
            frame5.contains("a "),
            "frame 5 must write narrow 'a' followed by ' ' to clear stale wide right half: {frame5:?}"
        );
        assert!(
            !frame5.contains('X'),
            "frame 5 must not redraw unchanged X at col 2: {frame5:?}"
        );
    }

    #[test]
    fn render_passthrough_leading_wide_char_spacer_clears_wrapped_end_col() {
        let mut pty = PtySession::new(TermSize { rows: 2, cols: 5 }).unwrap();
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();

        // Frame 1: fill both rows so col 4 on row 0 has 'e' and col 1 on row 1 has '2'.
        pty.feed_terminal(b"abcde12345");
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();

        // Frame 2: write "abcd中" so col 4 becomes LEADING_WIDE_CHAR_SPACER (" ") and "中" wraps to row 1.
        pty.feed_terminal("\x1b[1;1Habcd中".as_bytes());
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame2 = String::from_utf8(out).expect("valid UTF-8");
        let after_row0_col4 = frame2
            .split_once("\x1b[1;5H")
            .map(|(_, rest)| rest)
            .expect("leading wide spacer must move cursor to (0, 4)");
        let row0_col4_segment = after_row0_col4
            .split_once("\x1b[2;1H")
            .map(|(seg, _)| seg)
            .expect("wrapped wide char must move cursor to (1, 0)");
        assert!(
            row0_col4_segment.ends_with(' '),
            "leading wide spacer at rightmost col must write ' ' to clear stale 'e': {frame2:?}"
        );
        assert!(
            frame2.contains("\x1b[2;1H中\x1b[0m"),
            "wrapped wide char on row 1 must be followed by reset, not a spacer space: {frame2:?}"
        );
    }

    #[test]
    fn render_passthrough_emits_native_ansi16_and_resets_default_colors() {
        let mut pty = PtySession::new(TermSize { rows: 1, cols: 4 }).unwrap();
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();

        pty.feed_terminal(b"\x1b[34;41mA\x1b[39;49mB");
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame1 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(
            frame1.contains("\x1b[38;5;4m"),
            "expected native ANSI index 4 SGR for blue, got: {frame1:?}"
        );
        assert!(
            frame1.contains("\x1b[48;5;1m"),
            "expected native ANSI index 1 SGR for red bg, got: {frame1:?}"
        );
        assert!(
            !frame1.contains("\x1b[38;2;0;0;238m"),
            "must not emit hardcoded 1988 xterm RGB: {frame1:?}"
        );
        assert!(
            frame1.contains("\x1b[39m") && frame1.contains("\x1b[49m"),
            "default fg/bg must emit SGR 39/49 reset: {frame1:?}"
        );

        // Diff frame replacing colored cell 0 with default fg/bg without attributes changes.
        pty.feed_terminal(b"\x1b[1;1HC");
        out.clear();
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame2 = String::from_utf8(out).expect("valid UTF-8");
        assert!(
            frame2.contains("\x1b[39m") && frame2.contains("\x1b[49m") && frame2.contains('C'),
            "diff transition back to default fg/bg must emit SGR 39/49: {frame2:?}"
        );
    }

    #[test]
    fn render_nvim_preserves_default_transparent_colors_and_protects_pua_icon_diff() {
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();
        let base_cell = ScreenCell {
            ch: " ".to_string(),
            fg: Some((200, 200, 200)),
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            reverse: false,
        };
        let mut screen = CompositedScreen {
            rows: 1,
            cols: 3,
            cells: vec![
                ScreenCell {
                    ch: "\u{e5ff}".to_string(),
                    ..base_cell.clone()
                },
                base_cell.clone(),
                ScreenCell {
                    ch: "x".to_string(),
                    ..base_cell.clone()
                },
            ],
            cursor: Some((0, 2, CursorShape::Block)),
        };

        renderer.render_nvim(&mut out, &screen).unwrap();
        let frame1 = String::from_utf8(out.clone()).expect("valid UTF-8");
        assert!(
            frame1.contains("\x1b[49m"),
            "None bg in ScreenCell must emit SGR 49 reset for transparency: {frame1:?}"
        );

        // Diff frame changes only trailing space col 1 style; col 0 PUA icon must be re-emitted before it.
        screen.cells[1].fg = Some((100, 150, 200));
        out.clear();
        renderer.render_nvim(&mut out, &screen).unwrap();
        let frame2 = String::from_utf8(out).expect("valid UTF-8");
        assert!(
            frame2.contains("\u{e5ff}"),
            "diff updating trailing space after PUA icon must re-emit icon: {frame2:?}"
        );
        let icon_pos = frame2.find('\u{e5ff}').unwrap();
        let space_pos = frame2[icon_pos..].find(' ').map(|p| icon_pos + p).unwrap();
        assert!(icon_pos < space_pos, "PUA icon must precede its trailing space");
    }

    #[test]
    fn render_passthrough_emits_dim_and_strikethrough_sgr() {
        let mut pty = PtySession::new(TermSize { rows: 1, cols: 4 }).unwrap();
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();

        pty.feed_terminal(b"\x1b[2;9mAB\x1b[0mC");
        renderer
            .render_passthrough(&mut out, &pty.grid_snapshot())
            .unwrap();
        let frame = String::from_utf8(out).expect("valid UTF-8");
        assert!(
            frame.contains("\x1b[2m"),
            "dim attribute must emit SGR 2: {frame:?}"
        );
        assert!(
            frame.contains("\x1b[9m"),
            "strikethrough attribute must emit SGR 9: {frame:?}"
        );
    }

    #[test]
    fn encode_osc52_encodes_base64_payload() {
        assert_eq!(encode_osc52("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(encode_osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(encode_osc52(""), "\x1b]52;c;\x07");
    }

    #[test]
    fn render_nvim_reemits_wide_char_when_overlay_on_right_half_clears() {
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();
        let base_cell = ScreenCell {
            ch: " ".to_string(),
            fg: None,
            bg: None,
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            strikethrough: false,
            reverse: false,
        };
        let mut screen = CompositedScreen {
            rows: 1,
            cols: 3,
            cells: vec![
                ScreenCell {
                    ch: "中".to_string(),
                    ..base_cell.clone()
                },
                ScreenCell {
                    ch: String::new(),
                    ..base_cell.clone()
                },
                ScreenCell {
                    ch: "z".to_string(),
                    ..base_cell.clone()
                },
            ],
            cursor: Some((0, 2, CursorShape::Block)),
        };

        renderer.render_nvim(&mut out, &screen).unwrap();
        // Overlay covers right half (col 1) of wide char.
        screen.cells[1].ch = "X".to_string();
        out.clear();
        renderer.render_nvim(&mut out, &screen).unwrap();
        assert!(String::from_utf8(out.clone()).unwrap().contains('X'));

        // Overlay closes back to trailing wide-char spacer; col 0 must be re-emitted.
        screen.cells[1].ch.clear();
        out.clear();
        renderer.render_nvim(&mut out, &screen).unwrap();
        let frame = String::from_utf8(out).expect("valid UTF-8");
        assert!(
            frame.contains('中'),
            "closing overlay over wide char spacer must re-emit lead wide char: {frame:?}"
        );
    }
}
