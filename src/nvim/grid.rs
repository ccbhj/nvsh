use std::collections::HashMap;

use rmpv::Value;

/// Highlight attributes defined by Neovim `hl_attr_define`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HighlightAttr {
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
    pub reverse: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub undercurl: bool,
    pub strikethrough: bool,
}

/// Cursor shape for a Neovim UI mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Vertical,
    Horizontal,
}

/// Mode metadata provided by Neovim `mode_info_set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeInfo {
    pub name: String,
    pub cursor_shape: CursorShape,
    pub cell_percentage: u8,
}

/// Resolved terminal screen cell ready for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenCell {
    pub ch: String,
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub reverse: bool,
}

/// Flattened screen buffer produced by compositing grid 1 and overlaid windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositedScreen {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<ScreenCell>,
    pub cursor: Option<(u16, u16, CursorShape)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GridCell {
    text: String,
    hl_id: u64,
}

impl Default for GridCell {
    fn default() -> Self {
        Self {
            text: " ".to_string(),
            hl_id: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct Grid {
    rows: usize,
    cols: usize,
    cells: Vec<GridCell>,
}

impl Grid {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            cells: vec![GridCell::default(); rows.saturating_mul(cols)],
        }
    }

    fn clear(&mut self) {
        for cell in &mut self.cells {
            *cell = GridCell::default();
        }
    }

    fn resize(&mut self, new_rows: usize, new_cols: usize) {
        let mut new_cells = vec![GridCell::default(); new_rows.saturating_mul(new_cols)];
        let copy_rows = self.rows.min(new_rows);
        let copy_cols = self.cols.min(new_cols);
        for r in 0..copy_rows {
            for c in 0..copy_cols {
                new_cells[r * new_cols + c] = self.cells[r * self.cols + c].clone();
            }
        }
        self.rows = new_rows;
        self.cols = new_cols;
        self.cells = new_cells;
    }

    fn set_cell(&mut self, row: usize, col: usize, text: String, hl_id: u64) {
        if row < self.rows && col < self.cols {
            self.cells[row * self.cols + col] = GridCell { text, hl_id };
        }
    }

    fn scroll(&mut self, top: usize, bot: usize, left: usize, right: usize, rows: i64, cols: i64) {
        let bot = bot.min(self.rows);
        let right = right.min(self.cols);
        if top >= bot || left >= right {
            return;
        }

        let height = bot - top;
        if rows > 0 {
            let delta = (rows as usize).min(height);
            for r in top..(bot - delta) {
                for c in left..right {
                    self.cells[r * self.cols + c] =
                        self.cells[(r + delta) * self.cols + c].clone();
                }
            }
            for r in (bot - delta)..bot {
                for c in left..right {
                    self.cells[r * self.cols + c] = GridCell::default();
                }
            }
        } else if rows < 0 {
            let delta = ((-rows) as usize).min(height);
            for r in ((top + delta)..bot).rev() {
                for c in left..right {
                    self.cells[r * self.cols + c] =
                        self.cells[(r - delta) * self.cols + c].clone();
                }
            }
            for r in top..(top + delta) {
                for c in left..right {
                    self.cells[r * self.cols + c] = GridCell::default();
                }
            }
        }

        let width = right - left;
        if cols > 0 {
            let delta = (cols as usize).min(width);
            for r in top..bot {
                for c in left..(right - delta) {
                    self.cells[r * self.cols + c] =
                        self.cells[r * self.cols + (c + delta)].clone();
                }
                for c in (right - delta)..right {
                    self.cells[r * self.cols + c] = GridCell::default();
                }
            }
        } else if cols < 0 {
            let delta = ((-cols) as usize).min(width);
            for r in top..bot {
                for c in ((left + delta)..right).rev() {
                    self.cells[r * self.cols + c] =
                        self.cells[r * self.cols + (c - delta)].clone();
                }
                for c in left..(left + delta) {
                    self.cells[r * self.cols + c] = GridCell::default();
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct WindowPos {
    grid_id: u64,
    row: i64,
    col: i64,
    zindex: i64,
    compindex: i64,
    order: u64,
    visible: bool,
}

/// Maintains Neovim `ext_linegrid` grids, highlight table, windows, and mode/cursor state.
#[derive(Debug)]
pub struct GridState {
    default_fg: Option<(u8, u8, u8)>,
    default_bg: Option<(u8, u8, u8)>,
    transparent_bg: bool,
    hl_attrs: HashMap<u64, HighlightAttr>,
    grids: HashMap<u64, Grid>,
    windows: HashMap<u64, WindowPos>,
    next_win_order: u64,
    cursor_grid: u64,
    cursor_row: usize,
    cursor_col: usize,
    modes: Vec<ModeInfo>,
    current_mode_idx: usize,
    current_mode_name: String,
}

impl Default for GridState {
    fn default() -> Self {
        Self::new()
    }
}

impl GridState {
    pub fn new() -> Self {
        Self {
            default_fg: None,
            default_bg: None,
            transparent_bg: false,
            hl_attrs: HashMap::new(),
            grids: HashMap::new(),
            windows: HashMap::new(),
            next_win_order: 0,
            cursor_grid: 1,
            cursor_row: 0,
            cursor_col: 0,
            modes: Vec::new(),
            current_mode_idx: 0,
            current_mode_name: "normal".to_string(),
        }
    }

    pub fn default_fg(&self) -> Option<(u8, u8, u8)> {
        self.default_fg
    }

    pub fn default_bg(&self) -> Option<(u8, u8, u8)> {
        self.default_bg
    }

    pub fn transparent_bg(&self) -> bool {
        self.transparent_bg
    }

    pub fn set_transparent_bg(&mut self, transparent: bool) -> bool {
        if self.transparent_bg == transparent {
            return false;
        }
        self.transparent_bg = transparent;
        true
    }

    pub fn current_mode_name(&self) -> &str {
        &self.current_mode_name
    }

    pub fn size(&self) -> (usize, usize) {
        self.grids
            .get(&1)
            .map(|g| (g.rows, g.cols))
            .unwrap_or((0, 0))
    }

    /// Apply a batch of Neovim `redraw` events. Returns `true` if a `flush` event was seen.
    pub fn apply_redraw(&mut self, events: &[Value]) -> bool {
        let mut flushed = false;
        for event in events {
            let Some(items) = event.as_array() else {
                continue;
            };
            let Some(name) = items.first().and_then(|v| v.as_str()) else {
                continue;
            };
            if name == "flush" {
                flushed = true;
                continue;
            }
            for tuple in &items[1..] {
                let Some(args) = tuple.as_array() else {
                    continue;
                };
                self.handle_event(name, args);
            }
        }
        flushed
    }

    fn handle_event(&mut self, name: &str, args: &[Value]) {
        match name {
            "default_colors_set" => self.on_default_colors_set(args),
            "hl_attr_define" => self.on_hl_attr_define(args),
            "grid_resize" => self.on_grid_resize(args),
            "grid_clear" => self.on_grid_clear(args),
            "grid_line" => self.on_grid_line(args),
            "grid_scroll" => self.on_grid_scroll(args),
            "grid_cursor_goto" => self.on_grid_cursor_goto(args),
            "grid_destroy" => self.on_grid_destroy(args),
            "win_pos" => self.on_win_pos(args),
            "win_float_pos" => self.on_win_float_pos(args),
            "win_hide" => self.on_win_hide(args),
            "win_close" => self.on_win_close(args),
            "msg_set_pos" => self.on_msg_set_pos(args),
            "mode_info_set" => self.on_mode_info_set(args),
            "mode_change" => self.on_mode_change(args),
            _ => {}
        }
    }

    fn on_default_colors_set(&mut self, args: &[Value]) {
        if let Some(arg) = args.first() {
            self.default_fg = parse_rgb(arg);
        }
        if let Some(arg) = args.get(1) {
            self.default_bg = parse_rgb(arg);
        }
    }

    fn on_hl_attr_define(&mut self, args: &[Value]) {
        let Some(id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(rgb_map) = args.get(1).and_then(|v| v.as_map()) else {
            return;
        };

        let mut attr = HighlightAttr::default();
        for (k, v) in rgb_map {
            let Some(key) = k.as_str() else {
                continue;
            };
            match key {
                "foreground" => attr.fg = parse_rgb(v),
                "background" => attr.bg = parse_rgb(v),
                "reverse" => attr.reverse = v.as_bool().unwrap_or(false),
                "bold" => attr.bold = v.as_bool().unwrap_or(false),
                "italic" => attr.italic = v.as_bool().unwrap_or(false),
                "underline" => attr.underline = v.as_bool().unwrap_or(false),
                "undercurl" => attr.undercurl = v.as_bool().unwrap_or(false),
                "strikethrough" => attr.strikethrough = v.as_bool().unwrap_or(false),
                _ => {}
            }
        }
        self.hl_attrs.insert(id, attr);
    }

    fn on_grid_resize(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(width) = args.get(1).and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(height) = args.get(2).and_then(|v| v.as_u64()) else {
            return;
        };

        let cols = width as usize;
        let rows = height as usize;
        match self.grids.get_mut(&grid_id) {
            Some(grid) => grid.resize(rows, cols),
            None => {
                self.grids.insert(grid_id, Grid::new(rows, cols));
            }
        }
    }

    fn on_grid_clear(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        if let Some(grid) = self.grids.get_mut(&grid_id) {
            grid.clear();
        }
    }

    fn on_grid_line(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(row) = args.get(1).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(col_start) = args.get(2).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(cells) = args.get(3).and_then(|v| v.as_array()) else {
            return;
        };

        let Some(grid) = self.grids.get_mut(&grid_id) else {
            return;
        };

        let mut col = col_start;
        let mut current_hl: u64 = 0;

        for cell in cells {
            let Some(parts) = cell.as_array() else {
                continue;
            };
            let text = parts
                .first()
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(hl) = parts.get(1).and_then(|v| v.as_u64()) {
                current_hl = hl;
            }
            let repeat = parts
                .get(2)
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as usize;

            for _ in 0..repeat {
                grid.set_cell(row, col, text.clone(), current_hl);
                col += 1;
            }
        }
    }

    fn on_grid_scroll(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(top) = args.get(1).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(bot) = args.get(2).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(left) = args.get(3).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(right) = args.get(4).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(rows) = args.get(5).and_then(|v| v.as_i64()) else {
            return;
        };
        let cols = args.get(6).and_then(|v| v.as_i64()).unwrap_or(0);

        if let Some(grid) = self.grids.get_mut(&grid_id) {
            grid.scroll(top, bot, left, right, rows, cols);
        }
    }

    fn on_grid_cursor_goto(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(row) = args.get(1).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        let Some(col) = args.get(2).and_then(|v| v.as_u64()).map(|v| v as usize) else {
            return;
        };
        self.cursor_grid = grid_id;
        self.cursor_row = row;
        self.cursor_col = col;
    }

    fn on_grid_destroy(&mut self, args: &[Value]) {
        if let Some(grid_id) = args.first().and_then(|v| v.as_u64()) {
            self.grids.remove(&grid_id);
            self.windows.remove(&grid_id);
        }
    }

    fn on_win_pos(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(startrow) = args.get(2).and_then(|v| v.as_i64()) else {
            return;
        };
        let Some(startcol) = args.get(3).and_then(|v| v.as_i64()) else {
            return;
        };
        self.upsert_window(grid_id, startrow, startcol, 0, 0);
    }

    fn on_win_float_pos(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let anchor = args.get(2).and_then(|v| v.as_str()).unwrap_or("NW");
        let anchor_grid = args.get(3).and_then(|v| v.as_u64()).unwrap_or(1);
        let anchor_row = args.get(4).and_then(value_as_i64_round).unwrap_or(0);
        let anchor_col = args.get(5).and_then(value_as_i64_round).unwrap_or(0);
        let zindex = args.get(7).and_then(|v| v.as_i64()).unwrap_or(50);
        let compindex = args.get(8).and_then(|v| v.as_i64()).unwrap_or(0);

        let (ag_row, ag_col) = if anchor_grid == 1 {
            (0, 0)
        } else {
            self.windows
                .get(&anchor_grid)
                .filter(|w| w.visible)
                .map(|w| (w.row, w.col))
                .unwrap_or((0, 0))
        };

        let (height, width) = self
            .grids
            .get(&grid_id)
            .map(|g| (g.rows as i64, g.cols as i64))
            .unwrap_or((0, 0));

        let base_row = ag_row + anchor_row;
        let base_col = ag_col + anchor_col;
        let (row, col) = match anchor {
            "NE" => (base_row, base_col - width),
            "SW" => (base_row - height, base_col),
            "SE" => (base_row - height, base_col - width),
            _ => (base_row, base_col),
        };

        self.upsert_window(grid_id, row, col, zindex, compindex);
    }

    fn on_win_hide(&mut self, args: &[Value]) {
        if let Some(grid_id) = args.first().and_then(|v| v.as_u64())
            && let Some(win) = self.windows.get_mut(&grid_id)
        {
            win.visible = false;
        }
    }

    fn on_win_close(&mut self, args: &[Value]) {
        if let Some(grid_id) = args.first().and_then(|v| v.as_u64()) {
            self.windows.remove(&grid_id);
        }
    }

    fn on_msg_set_pos(&mut self, args: &[Value]) {
        let Some(grid_id) = args.first().and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(row) = args.get(1).and_then(|v| v.as_i64()) else {
            return;
        };
        let zindex = args.get(4).and_then(|v| v.as_i64()).unwrap_or(200);
        let compindex = args.get(5).and_then(|v| v.as_i64()).unwrap_or(0);
        self.upsert_window(grid_id, row, 0, zindex, compindex);
    }

    fn on_mode_info_set(&mut self, args: &[Value]) {
        let Some(info_list) = args.get(1).and_then(|v| v.as_array()) else {
            return;
        };
        let mut modes = Vec::with_capacity(info_list.len());
        for entry in info_list {
            let Some(map) = entry.as_map() else {
                continue;
            };
            let mut name = String::new();
            let mut cursor_shape = CursorShape::Block;
            let mut cell_percentage = 100u8;
            for (k, v) in map {
                let Some(key) = k.as_str() else {
                    continue;
                };
                match key {
                    "name" => name = v.as_str().unwrap_or("").to_string(),
                    "cursor_shape" => {
                        cursor_shape = match v.as_str().unwrap_or("block") {
                            "vertical" => CursorShape::Vertical,
                            "horizontal" => CursorShape::Horizontal,
                            _ => CursorShape::Block,
                        };
                    }
                    "cell_percentage" => {
                        if let Some(pct) = v.as_u64() {
                            cell_percentage = pct.min(100) as u8;
                        }
                    }
                    _ => {}
                }
            }
            modes.push(ModeInfo {
                name,
                cursor_shape,
                cell_percentage,
            });
        }
        self.modes = modes;
    }

    fn on_mode_change(&mut self, args: &[Value]) {
        if let Some(mode) = args.first().and_then(|v| v.as_str()) {
            self.current_mode_name = mode.to_string();
        }
        if let Some(idx) = args.get(1).and_then(|v| v.as_u64()) {
            self.current_mode_idx = idx as usize;
        }
    }

    fn upsert_window(
        &mut self,
        grid_id: u64,
        row: i64,
        col: i64,
        zindex: i64,
        compindex: i64,
    ) {
        self.next_win_order += 1;
        let order = self.next_win_order;
        self.windows.insert(
            grid_id,
            WindowPos {
                grid_id,
                row,
                col,
                zindex,
                compindex,
                order,
                visible: true,
            },
        );
    }

    fn resolve_cell(&self, cell: &GridCell) -> ScreenCell {
        let attr = if cell.hl_id == 0 {
            None
        } else {
            self.hl_attrs.get(&cell.hl_id)
        };

        let default_bg = if self.transparent_bg {
            None
        } else {
            self.default_bg
        };

        match attr {
            Some(a) => ScreenCell {
                ch: cell.text.clone(),
                fg: a.fg.or(self.default_fg),
                bg: a.bg.or(default_bg),
                bold: a.bold,
                dim: false,
                italic: a.italic,
                underline: a.underline || a.undercurl,
                strikethrough: a.strikethrough,
                reverse: a.reverse,
            },
            None => ScreenCell {
                ch: cell.text.clone(),
                fg: self.default_fg,
                bg: default_bg,
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                strikethrough: false,
                reverse: false,
            },
        }
    }

    /// Composite grid 1 and all visible window grids sorted by zindex into a flat screen buffer.
    pub fn composite(&self) -> CompositedScreen {
        let Some(base) = self.grids.get(&1) else {
            return CompositedScreen {
                rows: 0,
                cols: 0,
                cells: Vec::new(),
                cursor: None,
            };
        };

        let rows = base.rows;
        let cols = base.cols;
        let mut cells: Vec<ScreenCell> = base
            .cells
            .iter()
            .map(|c| self.resolve_cell(c))
            .collect();

        let mut visible_wins: Vec<&WindowPos> = self
            .windows
            .values()
            .filter(|w| w.visible && w.grid_id != 1)
            .collect();
        visible_wins.sort_by_key(|w| (w.zindex, w.compindex, w.order));

        for win in visible_wins {
            let Some(grid) = self.grids.get(&win.grid_id) else {
                continue;
            };
            for gr in 0..grid.rows {
                let sr = win.row + gr as i64;
                if sr < 0 || sr >= rows as i64 {
                    continue;
                }
                for gc in 0..grid.cols {
                    let sc = win.col + gc as i64;
                    if sc < 0 || sc >= cols as i64 {
                        continue;
                    }
                    let idx = (sr as usize) * cols + (sc as usize);
                    cells[idx] = self.resolve_cell(&grid.cells[gr * grid.cols + gc]);
                }
            }
        }

        let cursor_shape = self
            .modes
            .get(self.current_mode_idx)
            .map(|m| m.cursor_shape)
            .unwrap_or(CursorShape::Block);

        let cursor = if self.cursor_grid == 1 {
            Some((0i64, 0i64))
        } else {
            self.windows
                .get(&self.cursor_grid)
                .filter(|w| w.visible)
                .map(|w| (w.row, w.col))
        }
        .and_then(|(wr, wc)| {
            let sr = wr + self.cursor_row as i64;
            let sc = wc + self.cursor_col as i64;
            if sr >= 0 && sr < rows as i64 && sc >= 0 && sc < cols as i64 {
                Some((sr as u16, sc as u16, cursor_shape))
            } else {
                None
            }
        });

        CompositedScreen {
            rows,
            cols,
            cells,
            cursor,
        }
    }
}

fn parse_rgb(val: &Value) -> Option<(u8, u8, u8)> {
    let raw = val.as_i64()?;
    if raw < 0 {
        return None;
    }
    let rgb = raw as u32;
    Some(((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

fn value_as_i64_round(val: &Value) -> Option<i64> {
    if let Some(i) = val.as_i64() {
        Some(i)
    } else {
        val.as_f64().map(|f| f.round() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arr(items: Vec<Value>) -> Value {
        Value::Array(items)
    }

    #[test]
    fn default_colors_and_grid_resize() {
        let mut state = GridState::new();
        let flushed = state.apply_redraw(&[
            arr(vec![
                Value::from("default_colors_set"),
                arr(vec![
                    Value::from(0xE0E0E0),
                    Value::from(0x1E1E2E),
                    Value::from(-1),
                    Value::from(-1),
                    Value::from(-1),
                ]),
            ]),
            arr(vec![
                Value::from("grid_resize"),
                arr(vec![Value::from(1), Value::from(4), Value::from(3)]),
            ]),
            arr(vec![Value::from("flush")]),
        ]);

        assert!(flushed);
        assert_eq!(state.default_fg(), Some((0xE0, 0xE0, 0xE0)));
        assert_eq!(state.default_bg(), Some((0x1E, 0x1E, 0x2E)));

        let screen = state.composite();
        assert_eq!(screen.rows, 3);
        assert_eq!(screen.cols, 4);
        assert_eq!(screen.cells.len(), 12);
        assert_eq!(screen.cells[0].ch, " ");
        assert_eq!(screen.cells[0].fg, Some((0xE0, 0xE0, 0xE0)));
        assert_eq!(screen.cells[0].bg, Some((0x1E, 0x1E, 0x2E)));

        // Switching back to transparent/terminal default (-1) must clear stored RGB to None.
        state.apply_redraw(&[arr(vec![
            Value::from("default_colors_set"),
            arr(vec![
                Value::from(0xE0E0E0),
                Value::from(-1),
                Value::from(-1),
                Value::from(-1),
                Value::from(-1),
            ]),
        ])]);
        assert_eq!(state.default_fg(), Some((0xE0, 0xE0, 0xE0)));
        assert_eq!(state.default_bg(), None);
        let transparent = state.composite();
        assert_eq!(transparent.cells[0].bg, None);
    }

    #[test]
    fn grid_line_repeat_hl_inheritance_and_wide_char_spacer() {
        let mut state = GridState::new();
        state.apply_redraw(&[
            arr(vec![
                Value::from("hl_attr_define"),
                arr(vec![
                    Value::from(7),
                    Value::Map(vec![
                        (Value::from("foreground"), Value::from(0x00FF00)),
                        (Value::from("bold"), Value::from(true)),
                    ]),
                    Value::Map(vec![]),
                    Value::Array(vec![]),
                ]),
            ]),
            arr(vec![
                Value::from("grid_resize"),
                arr(vec![Value::from(1), Value::from(6), Value::from(2)]),
            ]),
            arr(vec![
                Value::from("grid_line"),
                arr(vec![
                    Value::from(1),
                    Value::from(0),
                    Value::from(0),
                    arr(vec![
                        arr(vec![Value::from("a"), Value::from(7), Value::from(2)]),
                        arr(vec![Value::from("中")]),
                        arr(vec![Value::from("")]),
                    ]),
                    Value::from(false),
                ]),
            ]),
        ]);

        let screen = state.composite();
        assert_eq!(screen.cells[0].ch, "a");
        assert_eq!(screen.cells[0].fg, Some((0x00, 0xFF, 0x00)));
        assert!(screen.cells[0].bold);
        assert_eq!(screen.cells[1].ch, "a");
        assert_eq!(screen.cells[1].fg, Some((0x00, 0xFF, 0x00)));
        assert_eq!(screen.cells[2].ch, "中");
        assert_eq!(screen.cells[2].fg, Some((0x00, 0xFF, 0x00)));
        assert_eq!(screen.cells[3].ch, "");
        assert_eq!(screen.cells[3].fg, Some((0x00, 0xFF, 0x00)));
    }

    #[test]
    fn grid_scroll_up_and_down() {
        let mut state = GridState::new();
        state.apply_redraw(&[
            arr(vec![
                Value::from("grid_resize"),
                arr(vec![Value::from(1), Value::from(3), Value::from(4)]),
            ]),
            arr(vec![
                Value::from("grid_line"),
                arr(vec![
                    Value::from(1),
                    Value::from(0),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("0")])]),
                ]),
                arr(vec![
                    Value::from(1),
                    Value::from(1),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("1")])]),
                ]),
                arr(vec![
                    Value::from(1),
                    Value::from(2),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("2")])]),
                ]),
                arr(vec![
                    Value::from(1),
                    Value::from(3),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("3")])]),
                ]),
            ]),
            // Scroll up 1 row within [0, 4)
            arr(vec![
                Value::from("grid_scroll"),
                arr(vec![
                    Value::from(1),
                    Value::from(0),
                    Value::from(4),
                    Value::from(0),
                    Value::from(3),
                    Value::from(1),
                    Value::from(0),
                ]),
            ]),
        ]);

        let up = state.composite();
        assert_eq!(up.cells[0].ch, "1");
        assert_eq!(up.cells[3].ch, "2");
        assert_eq!(up.cells[6].ch, "3");
        assert_eq!(up.cells[9].ch, " ");

        // Scroll down 1 row within [0, 4)
        state.apply_redraw(&[arr(vec![
            Value::from("grid_scroll"),
            arr(vec![
                Value::from(1),
                Value::from(0),
                Value::from(4),
                Value::from(0),
                Value::from(3),
                Value::from(-1),
                Value::from(0),
            ]),
        ])]);

        let down = state.composite();
        assert_eq!(down.cells[0].ch, " ");
        assert_eq!(down.cells[3].ch, "1");
        assert_eq!(down.cells[6].ch, "2");
        assert_eq!(down.cells[9].ch, "3");
    }

    #[test]
    fn win_float_pos_zindex_compositing_and_cursor() {
        let mut state = GridState::new();
        state.apply_redraw(&[
            arr(vec![
                Value::from("mode_info_set"),
                arr(vec![
                    Value::from(true),
                    arr(vec![
                        Value::Map(vec![
                            (Value::from("name"), Value::from("normal")),
                            (Value::from("cursor_shape"), Value::from("block")),
                        ]),
                        Value::Map(vec![
                            (Value::from("name"), Value::from("insert")),
                            (Value::from("cursor_shape"), Value::from("vertical")),
                        ]),
                    ]),
                ]),
            ]),
            arr(vec![
                Value::from("mode_change"),
                arr(vec![Value::from("insert"), Value::from(1)]),
            ]),
            arr(vec![
                Value::from("grid_resize"),
                arr(vec![Value::from(1), Value::from(5), Value::from(4)]),
                arr(vec![Value::from(2), Value::from(2), Value::from(2)]),
                arr(vec![Value::from(3), Value::from(2), Value::from(2)]),
            ]),
            arr(vec![
                Value::from("grid_line"),
                arr(vec![
                    Value::from(2),
                    Value::from(0),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("L"), Value::from(0), Value::from(2)])]),
                ]),
                arr(vec![
                    Value::from(3),
                    Value::from(0),
                    Value::from(0),
                    arr(vec![arr(vec![Value::from("H"), Value::from(0), Value::from(2)])]),
                ]),
            ]),
            // Higher zindex window (3) placed first, lower zindex window (2) placed second
            arr(vec![
                Value::from("win_float_pos"),
                arr(vec![
                    Value::from(3),
                    Value::from(1002),
                    Value::from("NW"),
                    Value::from(1),
                    Value::from(1),
                    Value::from(1),
                    Value::from(true),
                    Value::from(80),
                ]),
                arr(vec![
                    Value::from(2),
                    Value::from(1001),
                    Value::from("NW"),
                    Value::from(1),
                    Value::from(1),
                    Value::from(1),
                    Value::from(true),
                    Value::from(50),
                ]),
            ]),
            arr(vec![
                Value::from("grid_cursor_goto"),
                arr(vec![Value::from(3), Value::from(0), Value::from(1)]),
            ]),
        ]);

        let screen = state.composite();
        // Row 1, Col 1..3 should be covered by zindex 80 ("H") over zindex 50 ("L")
        assert_eq!(screen.cells[5 + 1].ch, "H");
        assert_eq!(screen.cells[5 + 2].ch, "H");
        assert_eq!(screen.cursor, Some((1, 2, CursorShape::Vertical)));
    }

    #[test]
    fn transparent_bg_suppresses_synthetic_default_bg_only() {
        let mut state = GridState::new();
        state.apply_redraw(&[
            arr(vec![
                Value::from("default_colors_set"),
                arr(vec![Value::from(0xC8D3F5), Value::from(0x000000)]),
            ]),
            arr(vec![
                Value::from("hl_attr_define"),
                arr(vec![
                    Value::from(7),
                    Value::Map(vec![(Value::from("background"), Value::from(0x24283B))]),
                ]),
            ]),
            arr(vec![
                Value::from("grid_resize"),
                arr(vec![Value::from(1), Value::from(2), Value::from(1)]),
            ]),
            arr(vec![
                Value::from("grid_line"),
                arr(vec![
                    Value::from(1),
                    Value::from(0),
                    Value::from(0),
                    arr(vec![
                        arr(vec![Value::from("a"), Value::from(0)]),
                        arr(vec![Value::from("b"), Value::from(7)]),
                    ]),
                ]),
            ]),
        ]);

        // Opaque mode treats rgb_bg=0 as literal #000000.
        assert!(!state.transparent_bg());
        let opaque = state.composite();
        assert_eq!(opaque.cells[0].bg, Some((0, 0, 0)));
        assert_eq!(opaque.cells[1].bg, Some((0x24, 0x28, 0x3B)));

        // Transparent mode resets default bg to None while preserving explicit highlight bg.
        assert!(state.set_transparent_bg(true));
        assert!(!state.set_transparent_bg(true));
        let trans = state.composite();
        assert_eq!(trans.cells[0].fg, Some((0xC8, 0xD3, 0xF5)));
        assert_eq!(trans.cells[0].bg, None);
        assert_eq!(trans.cells[1].bg, Some((0x24, 0x28, 0x3B)));
    }
}
