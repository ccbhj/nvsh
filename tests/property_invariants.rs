use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::extensions::DefaultShellExtensions;
use brush_core::{ProfileLoadBehavior, RcLoadBehavior, Shell};
use proptest::prelude::*;
use rmpv::Value;

use nvsh::nvim::grid::{CompositedScreen, CursorShape, GridState, ScreenCell};
use nvsh::render::TerminalRenderer;
use nvsh::session::HistoryStore;
use nvsh::shell::ansi::AnsiParser;
use nvsh::shell::lsp::{
    SEVERITY_ERROR, SEVERITY_WARNING, complete_prompt, diagnose_prompt, format_prompt,
    hover_prompt, on_type_format_prompt,
};
use nvsh::shell::pty::{PassthroughCell, PassthroughGrid};
use nvsh::types::{AnsiColor, OutputLine, PromptTextEdit};

fn proptest_cfg(default_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(default_cases);
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

// ============================================================================
// Property 1: AnsiParser — arbitrary bytes, span UTF-8 bounds, chunk invariance
// ============================================================================

fn ansi_token_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        // Printable ASCII & whitespace
        "[a-zA-Z0-9 _./:=+-]{1,8}".prop_map(String::into_bytes),
        // Multibyte UTF-8 (2-byte Latin/Greek/combining, 3-byte CJK, 4-byte emoji)
        prop::sample::select(vec![
            "é".as_bytes().to_vec(),
            "α".as_bytes().to_vec(),
            "e\u{0301}".as_bytes().to_vec(),
            "你好".as_bytes().to_vec(),
            "世界".as_bytes().to_vec(),
            "🚀".as_bytes().to_vec(),
        ]),
        // Raw arbitrary bytes including invalid UTF-8 and control bytes
        prop::collection::vec(any::<u8>(), 1..=6),
        // Control characters
        prop::sample::select(vec![
            b"\n".to_vec(),
            b"\r".to_vec(),
            b"\r\n".to_vec(),
            b"\x08".to_vec(),
            b"\t".to_vec(),
            b"\x00".to_vec(),
        ]),
        // Standard SGR attributes & 16-color codes
        (0u16..=110).prop_map(|code| format!("\x1b[{code}m").into_bytes()),
        // Compound SGR sequences
        (
            prop::sample::select(vec![0u16, 1, 3, 4, 7, 22, 23, 24, 27]),
            prop::sample::select(vec![30u16, 31, 32, 37, 39, 90, 94]),
            prop::sample::select(vec![40u16, 42, 47, 49, 100, 102]),
        )
            .prop_map(|(a, fg, bg)| format!("\x1b[{a};{fg};{bg}m").into_bytes()),
        // Extended 256-color SGR (semicolon & colon forms)
        (prop::bool::ANY, prop::bool::ANY, any::<u8>()).prop_map(|(is_bg, colon, idx)| {
            let lead = if is_bg { 48 } else { 38 };
            let sep = if colon { ':' } else { ';' };
            format!("\x1b[{lead}{sep}5{sep}{idx}m").into_bytes()
        }),
        // Extended 24-bit RGB SGR (semicolon, colon, and ISO double-colon forms)
        (
            prop::bool::ANY,
            0u8..=2,
            any::<u8>(),
            any::<u8>(),
            any::<u8>(),
        )
            .prop_map(|(is_bg, form, r, g, b)| {
                let lead = if is_bg { 48 } else { 38 };
                match form {
                    0 => format!("\x1b[{lead};2;{r};{g};{b}m").into_bytes(),
                    1 => format!("\x1b[{lead}:2:{r}:{g}:{b}m").into_bytes(),
                    _ => format!("\x1b[{lead}:2::{r}:{g}:{b}m").into_bytes(),
                }
            }),
        // Truncated / malformed SGR and CSI sequences
        prop::sample::select(vec![
            b"\x1b[m".to_vec(),
            b"\x1b[38;5m".to_vec(),
            b"\x1b[38;2;1;2m".to_vec(),
            b"\x1b[38:9:1m".to_vec(),
            b"\x1b[48;2m".to_vec(),
            b"\x1b[K".to_vec(),
            b"\x1b[0K".to_vec(),
            b"\x1b[1K".to_vec(),
            b"\x1b[2K".to_vec(),
            b"\x1b[9K".to_vec(),
            b"\x1b[J".to_vec(),
            b"\x1b[0J".to_vec(),
            b"\x1b[2J".to_vec(),
            b"\x1b[3J".to_vec(),
            b"\x1b[H".to_vec(),
            b"\x1b[1;1H".to_vec(),
            b"\x1b[0;0H".to_vec(),
            b"\x1b[2;3H".to_vec(),
            b"\x1b[1;1f".to_vec(),
            b"\x1b[?47h".to_vec(),
            b"\x1b[?47l".to_vec(),
            b"\x1b[?1047h".to_vec(),
            b"\x1b[?1047l".to_vec(),
            b"\x1b[?1049h".to_vec(),
            b"\x1b[?1049l".to_vec(),
        ]),
    ]
}

fn ansi_stream_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(ansi_token_strategy(), 0..=40).prop_map(|tokens| {
        let mut out = Vec::new();
        for tok in tokens {
            out.extend_from_slice(&tok);
        }
        out
    })
}

fn check_output_line_invariants(line: &OutputLine) -> Result<(), TestCaseError> {
    let mut prev_end = 0usize;
    for span in &line.spans {
        prop_assert!(
            span.start_col < span.end_col,
            "span must be non-empty: {span:?} in {:?}",
            line.text
        );
        prop_assert!(
            span.end_col <= line.text.len(),
            "span end {} exceeds text len {} in {:?}",
            span.end_col,
            line.text.len(),
            line.text
        );
        prop_assert!(
            line.text.is_char_boundary(span.start_col),
            "span start {} not a UTF-8 char boundary in {:?}",
            span.start_col,
            line.text
        );
        prop_assert!(
            line.text.is_char_boundary(span.end_col),
            "span end {} not a UTF-8 char boundary in {:?}",
            span.end_col,
            line.text
        );
        prop_assert!(
            prev_end <= span.start_col,
            "spans overlap or out of order: prev_end={prev_end}, start={}",
            span.start_col
        );
        prop_assert!(
            span.fg.is_some()
                || span.bg.is_some()
                || span.bold
                || span.dim
                || span.italic
                || span.underline
                || span.strikethrough,
            "default-styled span should not be emitted: {span:?}"
        );
        if let Some(AnsiColor::Indexed(idx)) = span.fg {
            prop_assert!(idx < 16, "ANSI indexed fg must stay in 0..16, got {idx}");
        }
        if let Some(AnsiColor::Indexed(idx)) = span.bg {
            prop_assert!(idx < 16, "ANSI indexed bg must stay in 0..16, got {idx}");
        }
        prev_end = span.end_col;
    }
    Ok(())
}

fn feed_chunked(
    bytes: &[u8],
    chunk_sizes: &[usize],
) -> Result<Vec<OutputLine>, TestCaseError> {
    let mut parser = AnsiParser::new();
    let mut lines = Vec::new();
    let mut offset = 0usize;
    let mut size_idx = 0usize;
    while offset < bytes.len() {
        let sz = chunk_sizes[size_idx % chunk_sizes.len()];
        size_idx += 1;
        let end = offset.saturating_add(sz).min(bytes.len());
        let chunk = parser.feed(&bytes[offset..end]);
        for line in &chunk.completed_lines {
            check_output_line_invariants(line)?;
        }
        if let Some(ref partial) = chunk.partial_line {
            check_output_line_invariants(partial)?;
        }
        let mut rem = chunk.rewind_lines;
        while rem > 0 && !lines.is_empty() {
            lines.pop();
            rem -= 1;
        }
        lines.extend(chunk.completed_lines);
        offset = end;
        if sz == 0 && size_idx >= chunk_sizes.len() {
            let tail = parser.feed(&bytes[offset..]);
            for line in &tail.completed_lines {
                check_output_line_invariants(line)?;
            }
            if let Some(ref partial) = tail.partial_line {
                check_output_line_invariants(partial)?;
            }
            let mut rem = tail.rewind_lines;
            while rem > 0 && !lines.is_empty() {
                lines.pop();
                rem -= 1;
            }
            lines.extend(tail.completed_lines);
            break;
        }
    }
    if let Some(flushed) = parser.flush_partial() {
        check_output_line_invariants(&flushed)?;
        lines.push(flushed);
    }
    prop_assert!(parser.flush_partial().is_none());
    Ok(lines)
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    #[test]
    fn ansi_parser_arbitrary_bytes_span_invariants(
        bytes in ansi_stream_strategy(),
        chunk_sizes in prop::collection::vec(0usize..=12, 1..=64),
    ) {
        // Single-chunk and split-chunk feeds must never panic and must always emit well-formed,
        // non-overlapping UTF-8 char-boundary spans.
        let _ = feed_chunked(&bytes, &[bytes.len().max(1)])?;
        let _ = feed_chunked(&bytes, &chunk_sizes)?;

        let mut parser = AnsiParser::new();
        let _ = parser.feed(&bytes);
        parser.discard_partial();
        prop_assert!(parser.flush_partial().is_none());
    }

    #[test]
    fn ansi_parser_arbitrary_bytes_and_chunking_invariants(
        bytes in ansi_stream_strategy(),
        chunk_sizes in prop::collection::vec(0usize..=12, 1..=64),
    ) {
        let whole_lines = feed_chunked(&bytes, &[bytes.len().max(1)])?;

        // Check every 2-chunk split point so chunk-boundary bugs shrink directly to minimal bytes.
        for cut in 1..bytes.len() {
            let mut two_chunk_parser = AnsiParser::new();
            let mut two_chunk_lines = Vec::new();
            let c1 = two_chunk_parser.feed(&bytes[..cut]);
            for line in &c1.completed_lines {
                check_output_line_invariants(line)?;
            }
            let mut rem = c1.rewind_lines;
            while rem > 0 && !two_chunk_lines.is_empty() {
                two_chunk_lines.pop();
                rem -= 1;
            }
            two_chunk_lines.extend(c1.completed_lines);
            let c2 = two_chunk_parser.feed(&bytes[cut..]);
            for line in &c2.completed_lines {
                check_output_line_invariants(line)?;
            }
            let mut rem = c2.rewind_lines;
            while rem > 0 && !two_chunk_lines.is_empty() {
                two_chunk_lines.pop();
                rem -= 1;
            }
            two_chunk_lines.extend(c2.completed_lines);
            if let Some(flushed) = two_chunk_parser.flush_partial() {
                check_output_line_invariants(&flushed)?;
                two_chunk_lines.push(flushed);
            }
            prop_assert_eq!(
                &whole_lines,
                &two_chunk_lines,
                "2-chunk split at byte {} of {:?} diverged from single-chunk feed",
                cut,
                &bytes
            );
        }

        // Arbitrary multi-chunk split.
        let chunked_lines = feed_chunked(&bytes, &chunk_sizes)?;
        prop_assert_eq!(whole_lines, chunked_lines);
    }
}

// ============================================================================
// Property 2: GridState — arbitrary redraw events & float zindex compositing
// ============================================================================

#[derive(Debug, Clone)]
struct GenLineCell {
    text: String,
    hl_id: Option<u64>,
    repeat: Option<u64>,
}

#[derive(Debug, Clone)]
enum GenRedrawOp {
    DefaultColorsSet {
        fg: i64,
        bg: i64,
    },
    HlAttrDefine {
        id: u64,
        fg: Option<i64>,
        bg: Option<i64>,
        bold: bool,
        italic: bool,
        underline: bool,
        undercurl: bool,
        reverse: bool,
    },
    ModeChange {
        mode_idx: u64,
    },
    GridResize {
        grid_id: u64,
        cols: u64,
        rows: u64,
    },
    GridClear {
        grid_id: u64,
    },
    GridLine {
        grid_id: u64,
        row: u64,
        col_start: u64,
        cells: Vec<GenLineCell>,
    },
    GridScroll {
        grid_id: u64,
        top: u64,
        bot: u64,
        left: u64,
        right: u64,
        rows: i64,
        cols: i64,
    },
    WinPos {
        grid_id: u64,
        row: i64,
        col: i64,
    },
    WinFloatPos {
        grid_id: u64,
        anchor: &'static str,
        anchor_grid: u64,
        anchor_row: i64,
        anchor_col: i64,
        use_f64: bool,
        zindex: i64,
        compindex: i64,
    },
    WinHide {
        grid_id: u64,
    },
    WinClose {
        grid_id: u64,
    },
    GridDestroy {
        grid_id: u64,
    },
    MsgSetPos {
        grid_id: u64,
        row: i64,
        zindex: i64,
    },
    GridCursorGoto {
        grid_id: u64,
        row: u64,
        col: u64,
    },
    Flush,
}

fn gen_line_cell_strategy() -> impl Strategy<Value = GenLineCell> {
    (
        prop::sample::select(vec![
            "a".to_string(),
            "z".to_string(),
            " ".to_string(),
            "中".to_string(),
            "".to_string(),
            "🚀".to_string(),
        ]),
        prop::option::of(0u64..=8),
        prop::option::of(0u64..=6),
    )
        .prop_map(|(text, hl_id, repeat)| GenLineCell {
            text,
            hl_id,
            repeat,
        })
}

fn gen_redraw_op_strategy() -> impl Strategy<Value = GenRedrawOp> {
    prop_oneof![
        (-1i64..=0xFFFFFF, -1i64..=0xFFFFFF)
            .prop_map(|(fg, bg)| GenRedrawOp::DefaultColorsSet { fg, bg }),
        (
            1u64..=8,
            prop::option::of(-1i64..=0xFFFFFF),
            prop::option::of(-1i64..=0xFFFFFF),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(id, fg, bg, bold, italic, underline, undercurl, reverse)| {
                    GenRedrawOp::HlAttrDefine {
                        id,
                        fg,
                        bg,
                        bold,
                        italic,
                        underline,
                        undercurl,
                        reverse,
                    }
                },
            ),
        (0u64..=4).prop_map(|mode_idx| GenRedrawOp::ModeChange { mode_idx }),
        (1u64..=5, 0u64..=14, 0u64..=10)
            .prop_map(|(grid_id, cols, rows)| GenRedrawOp::GridResize {
                grid_id,
                cols,
                rows
            }),
        (1u64..=5).prop_map(|grid_id| GenRedrawOp::GridClear { grid_id }),
        (
            1u64..=5,
            0u64..=12,
            0u64..=16,
            prop::collection::vec(gen_line_cell_strategy(), 0..=8),
        )
            .prop_map(|(grid_id, row, col_start, cells)| GenRedrawOp::GridLine {
                grid_id,
                row,
                col_start,
                cells,
            }),
        (
            1u64..=5,
            0u64..=12,
            0u64..=12,
            0u64..=16,
            0u64..=16,
            -16i64..=16,
            -16i64..=16,
        )
            .prop_map(|(grid_id, top, bot, left, right, rows, cols)| {
                GenRedrawOp::GridScroll {
                    grid_id,
                    top,
                    bot,
                    left,
                    right,
                    rows,
                    cols,
                }
            }),
        (2u64..=5, -4i64..=12, -4i64..=16)
            .prop_map(|(grid_id, row, col)| GenRedrawOp::WinPos { grid_id, row, col }),
        (
            2u64..=5,
            prop::sample::select(vec!["NW", "NE", "SW", "SE", "UNKNOWN"]),
            1u64..=5,
            -6i64..=12,
            -6i64..=16,
            any::<bool>(),
            -20i64..=250,
            0i64..=5,
        )
            .prop_map(
                |(grid_id, anchor, anchor_grid, anchor_row, anchor_col, use_f64, zindex, compindex)| {
                    GenRedrawOp::WinFloatPos {
                        grid_id,
                        anchor,
                        anchor_grid,
                        anchor_row,
                        anchor_col,
                        use_f64,
                        zindex,
                        compindex,
                    }
                },
            ),
        (2u64..=5).prop_map(|grid_id| GenRedrawOp::WinHide { grid_id }),
        (2u64..=5).prop_map(|grid_id| GenRedrawOp::WinClose { grid_id }),
        (2u64..=5).prop_map(|grid_id| GenRedrawOp::GridDestroy { grid_id }),
        (2u64..=5, -2i64..=12, 100i64..=300)
            .prop_map(|(grid_id, row, zindex)| GenRedrawOp::MsgSetPos {
                grid_id,
                row,
                zindex
            }),
        (1u64..=5, 0u64..=14, 0u64..=18)
            .prop_map(|(grid_id, row, col)| GenRedrawOp::GridCursorGoto { grid_id, row, col }),
        Just(GenRedrawOp::Flush),
    ]
}

fn op_to_redraw_event(op: &GenRedrawOp) -> Value {
    match op {
        GenRedrawOp::DefaultColorsSet { fg, bg } => Value::Array(vec![
            Value::from("default_colors_set"),
            Value::Array(vec![Value::from(*fg), Value::from(*bg)]),
        ]),
        GenRedrawOp::HlAttrDefine {
            id,
            fg,
            bg,
            bold,
            italic,
            underline,
            undercurl,
            reverse,
        } => {
            let mut entries = vec![
                (Value::from("bold"), Value::from(*bold)),
                (Value::from("italic"), Value::from(*italic)),
                (Value::from("underline"), Value::from(*underline)),
                (Value::from("undercurl"), Value::from(*undercurl)),
                (Value::from("reverse"), Value::from(*reverse)),
            ];
            if let Some(c) = fg {
                entries.push((Value::from("foreground"), Value::from(*c)));
            }
            if let Some(c) = bg {
                entries.push((Value::from("background"), Value::from(*c)));
            }
            Value::Array(vec![
                Value::from("hl_attr_define"),
                Value::Array(vec![
                    Value::from(*id),
                    Value::Map(entries),
                    Value::Map(vec![]),
                    Value::Array(vec![]),
                ]),
            ])
        }
        GenRedrawOp::ModeChange { mode_idx } => Value::Array(vec![
            Value::from("mode_change"),
            Value::Array(vec![Value::from("insert"), Value::from(*mode_idx)]),
        ]),
        GenRedrawOp::GridResize {
            grid_id,
            cols,
            rows,
        } => Value::Array(vec![
            Value::from("grid_resize"),
            Value::Array(vec![
                Value::from(*grid_id),
                Value::from(*cols),
                Value::from(*rows),
            ]),
        ]),
        GenRedrawOp::GridClear { grid_id } => Value::Array(vec![
            Value::from("grid_clear"),
            Value::Array(vec![Value::from(*grid_id)]),
        ]),
        GenRedrawOp::GridLine {
            grid_id,
            row,
            col_start,
            cells,
        } => {
            let encoded_cells = cells
                .iter()
                .map(|c| {
                    let mut arr = vec![Value::from(c.text.as_str())];
                    if let Some(hl) = c.hl_id {
                        arr.push(Value::from(hl));
                        if let Some(rep) = c.repeat {
                            arr.push(Value::from(rep));
                        }
                    } else if let Some(rep) = c.repeat {
                        arr.push(Value::Nil);
                        arr.push(Value::from(rep));
                    }
                    Value::Array(arr)
                })
                .collect();
            Value::Array(vec![
                Value::from("grid_line"),
                Value::Array(vec![
                    Value::from(*grid_id),
                    Value::from(*row),
                    Value::from(*col_start),
                    Value::Array(encoded_cells),
                    Value::from(false),
                ]),
            ])
        }
        GenRedrawOp::GridScroll {
            grid_id,
            top,
            bot,
            left,
            right,
            rows,
            cols,
        } => Value::Array(vec![
            Value::from("grid_scroll"),
            Value::Array(vec![
                Value::from(*grid_id),
                Value::from(*top),
                Value::from(*bot),
                Value::from(*left),
                Value::from(*right),
                Value::from(*rows),
                Value::from(*cols),
            ]),
        ]),
        GenRedrawOp::WinPos { grid_id, row, col } => Value::Array(vec![
            Value::from("win_pos"),
            Value::Array(vec![
                Value::from(*grid_id),
                Value::from(1000 + *grid_id),
                Value::from(*row),
                Value::from(*col),
                Value::from(4u64),
                Value::from(4u64),
            ]),
        ]),
        GenRedrawOp::WinFloatPos {
            grid_id,
            anchor,
            anchor_grid,
            anchor_row,
            anchor_col,
            use_f64,
            zindex,
            compindex,
        } => {
            let row_val = if *use_f64 {
                Value::from(*anchor_row as f64)
            } else {
                Value::from(*anchor_row)
            };
            let col_val = if *use_f64 {
                Value::from(*anchor_col as f64)
            } else {
                Value::from(*anchor_col)
            };
            Value::Array(vec![
                Value::from("win_float_pos"),
                Value::Array(vec![
                    Value::from(*grid_id),
                    Value::from(2000 + *grid_id),
                    Value::from(*anchor),
                    Value::from(*anchor_grid),
                    row_val,
                    col_val,
                    Value::from(true),
                    Value::from(*zindex),
                    Value::from(*compindex),
                ]),
            ])
        }
        GenRedrawOp::WinHide { grid_id } => Value::Array(vec![
            Value::from("win_hide"),
            Value::Array(vec![Value::from(*grid_id)]),
        ]),
        GenRedrawOp::WinClose { grid_id } => Value::Array(vec![
            Value::from("win_close"),
            Value::Array(vec![Value::from(*grid_id)]),
        ]),
        GenRedrawOp::GridDestroy { grid_id } => Value::Array(vec![
            Value::from("grid_destroy"),
            Value::Array(vec![Value::from(*grid_id)]),
        ]),
        GenRedrawOp::MsgSetPos {
            grid_id,
            row,
            zindex,
        } => Value::Array(vec![
            Value::from("msg_set_pos"),
            Value::Array(vec![
                Value::from(*grid_id),
                Value::from(*row),
                Value::from(false),
                Value::from(""),
                Value::from(*zindex),
            ]),
        ]),
        GenRedrawOp::GridCursorGoto { grid_id, row, col } => Value::Array(vec![
            Value::from("grid_cursor_goto"),
            Value::Array(vec![
                Value::from(*grid_id),
                Value::from(*row),
                Value::from(*col),
            ]),
        ]),
        GenRedrawOp::Flush => Value::Array(vec![Value::from("flush")]),
    }
}

fn anchor_origin(
    anchor: &str,
    anchor_row: i64,
    anchor_col: i64,
    height: usize,
    width: usize,
) -> (i64, i64) {
    let h = height as i64;
    let w = width as i64;
    match anchor {
        "NE" => (anchor_row, anchor_col - w),
        "SW" => (anchor_row - h, anchor_col),
        "SE" => (anchor_row - h, anchor_col - w),
        _ => (anchor_row, anchor_col),
    }
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    #[test]
    fn grid_state_arbitrary_redraw_and_float_compositing_invariants(
        ops in prop::collection::vec(gen_redraw_op_strategy(), 1..=60),
    ) {
        let mut state = GridState::new();
        state.apply_redraw(&[Value::Array(vec![
            Value::from("mode_info_set"),
            Value::Array(vec![
                Value::from(true),
                Value::Array(vec![
                    Value::Map(vec![
                        (Value::from("name"), Value::from("normal")),
                        (Value::from("cursor_shape"), Value::from("block")),
                    ]),
                    Value::Map(vec![
                        (Value::from("name"), Value::from("insert")),
                        (Value::from("cursor_shape"), Value::from("vertical")),
                    ]),
                    Value::Map(vec![
                        (Value::from("name"), Value::from("replace")),
                        (Value::from("cursor_shape"), Value::from("horizontal")),
                    ]),
                ]),
            ]),
        ])]);

        for op in &ops {
            let ev = op_to_redraw_event(op);
            let saw_flush = state.apply_redraw(&[ev]);
            prop_assert_eq!(saw_flush, matches!(op, GenRedrawOp::Flush));

            let screen = state.composite();
            let (sz_rows, sz_cols) = state.size();
            prop_assert_eq!((screen.rows, screen.cols), (sz_rows, sz_cols));
            prop_assert_eq!(screen.cells.len(), screen.rows * screen.cols);

            if screen.rows == 0 || screen.cols == 0 {
                prop_assert!(screen.cursor.is_none());
            } else if let Some((cr, cc, _)) = screen.cursor {
                prop_assert!((cr as usize) < screen.rows);
                prop_assert!((cc as usize) < screen.cols);
            }
        }
    }

    #[test]
    fn grid_state_higher_zindex_float_always_wins_overlap(
        base_rows in 1usize..=12,
        base_cols in 1usize..=14,
        low_rows in 1usize..=6,
        low_cols in 1usize..=6,
        high_rows in 1usize..=6,
        high_cols in 1usize..=6,
        low_anchor in prop::sample::select(vec!["NW", "NE", "SW", "SE"]),
        high_anchor in prop::sample::select(vec!["NW", "NE", "SW", "SE"]),
        low_row in -4i64..=12,
        low_col in -4i64..=14,
        high_row in -4i64..=12,
        high_col in -4i64..=14,
        z_low in -50i64..=150,
        z_delta in 1i64..=100,
        high_first in any::<bool>(),
    ) {
        let z_high = z_low + z_delta;
        let mut state = GridState::new();

        let mut events = vec![
            op_to_redraw_event(&GenRedrawOp::HlAttrDefine {
                id: 1,
                fg: Some(0x112233),
                bg: Some(0x445566),
                bold: false,
                italic: true,
                underline: false,
                undercurl: false,
                reverse: false,
            }),
            op_to_redraw_event(&GenRedrawOp::HlAttrDefine {
                id: 2,
                fg: Some(0xAABBCC),
                bg: Some(0xDDEEFF),
                bold: true,
                italic: false,
                underline: true,
                undercurl: false,
                reverse: false,
            }),
            op_to_redraw_event(&GenRedrawOp::GridResize {
                grid_id: 1,
                cols: base_cols as u64,
                rows: base_rows as u64,
            }),
            op_to_redraw_event(&GenRedrawOp::GridResize {
                grid_id: 2,
                cols: low_cols as u64,
                rows: low_rows as u64,
            }),
            op_to_redraw_event(&GenRedrawOp::GridResize {
                grid_id: 3,
                cols: high_cols as u64,
                rows: high_rows as u64,
            }),
        ];

        for r in 0..low_rows {
            events.push(op_to_redraw_event(&GenRedrawOp::GridLine {
                grid_id: 2,
                row: r as u64,
                col_start: 0,
                cells: vec![GenLineCell {
                    text: "L".to_string(),
                    hl_id: Some(1),
                    repeat: Some(low_cols as u64),
                }],
            }));
        }
        for r in 0..high_rows {
            events.push(op_to_redraw_event(&GenRedrawOp::GridLine {
                grid_id: 3,
                row: r as u64,
                col_start: 0,
                cells: vec![GenLineCell {
                    text: "H".to_string(),
                    hl_id: Some(2),
                    repeat: Some(high_cols as u64),
                }],
            }));
        }

        let low_pos = op_to_redraw_event(&GenRedrawOp::WinFloatPos {
            grid_id: 2,
            anchor: low_anchor,
            anchor_grid: 1,
            anchor_row: low_row,
            anchor_col: low_col,
            use_f64: false,
            zindex: z_low,
            compindex: 10,
        });
        let high_pos = op_to_redraw_event(&GenRedrawOp::WinFloatPos {
            grid_id: 3,
            anchor: high_anchor,
            anchor_grid: 1,
            anchor_row: high_row,
            anchor_col: high_col,
            use_f64: false,
            zindex: z_high,
            compindex: 0,
        });
        if high_first {
            events.push(high_pos);
            events.push(low_pos);
        } else {
            events.push(low_pos);
            events.push(high_pos);
        }

        state.apply_redraw(&events);
        let screen = state.composite();
        prop_assert_eq!(screen.cells.len(), base_rows * base_cols);

        let (low_r0, low_c0) = anchor_origin(low_anchor, low_row, low_col, low_rows, low_cols);
        let (high_r0, high_c0) = anchor_origin(high_anchor, high_row, high_col, high_rows, high_cols);

        for r in 0..base_rows {
            for c in 0..base_cols {
                let ri = r as i64;
                let ci = c as i64;
                let in_low = ri >= low_r0
                    && ri < low_r0 + low_rows as i64
                    && ci >= low_c0
                    && ci < low_c0 + low_cols as i64;
                let in_high = ri >= high_r0
                    && ri < high_r0 + high_rows as i64
                    && ci >= high_c0
                    && ci < high_c0 + high_cols as i64;
                let cell = &screen.cells[r * base_cols + c];
                if in_high {
                    prop_assert_eq!(&cell.ch, "H");
                    prop_assert_eq!(cell.fg, Some((0xAA, 0xBB, 0xCC)));
                    prop_assert!(cell.bold);
                } else if in_low {
                    prop_assert_eq!(&cell.ch, "L");
                    prop_assert_eq!(cell.fg, Some((0x11, 0x22, 0x33)));
                    prop_assert!(cell.italic);
                } else {
                    prop_assert_eq!(&cell.ch, " ");
                }
            }
        }

        // Hiding the higher-zindex float immediately exposes the lower-zindex float underneath.
        state.apply_redraw(&[op_to_redraw_event(&GenRedrawOp::WinHide { grid_id: 3 })]);
        let after_hide = state.composite();
        for r in 0..base_rows {
            for c in 0..base_cols {
                let ri = r as i64;
                let ci = c as i64;
                let in_low = ri >= low_r0
                    && ri < low_r0 + low_rows as i64
                    && ci >= low_c0
                    && ci < low_c0 + low_cols as i64;
                let cell = &after_hide.cells[r * base_cols + c];
                if in_low {
                    prop_assert_eq!(&cell.ch, "L");
                } else {
                    prop_assert_eq!(&cell.ch, " ");
                }
            }
        }
    }
}

// ============================================================================
// Property 3: TerminalRenderer — valid UTF-8, diff minimality, invalidation
// ============================================================================

fn cursor_shape_strategy() -> impl Strategy<Value = CursorShape> {
    prop::sample::select(vec![
        CursorShape::Block,
        CursorShape::Vertical,
        CursorShape::Horizontal,
    ])
}

fn screen_cell_strategy() -> impl Strategy<Value = ScreenCell> {
    (
        prop::sample::select(vec![
            " ".to_string(),
            "a".to_string(),
            "Z".to_string(),
            "中".to_string(),
            "".to_string(),
            "🚀".to_string(),
            "\u{e5ff}".to_string(),
        ]),
        prop::option::of((any::<u8>(), any::<u8>(), any::<u8>())),
        prop::option::of((any::<u8>(), any::<u8>(), any::<u8>())),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(ch, fg, bg, bold, dim, italic, underline, strikethrough, reverse)| {
            ScreenCell {
                ch,
                fg,
                bg,
                bold,
                dim,
                italic,
                underline,
                strikethrough,
                reverse,
            }
        })
}

fn composited_screen_strategy() -> impl Strategy<Value = CompositedScreen> {
    (0usize..=6, 0usize..=10).prop_flat_map(|(rows, cols)| {
        let len = rows * cols;
        (
            Just(rows),
            Just(cols),
            prop::collection::vec(screen_cell_strategy(), len..=len),
            prop::option::of((0u16..=8, 0u16..=12, cursor_shape_strategy())),
        )
            .prop_map(|(rows, cols, cells, cursor)| CompositedScreen {
                rows,
                cols,
                cells,
                cursor,
            })
    })
}

fn ansi_color_strategy() -> impl Strategy<Value = Option<AnsiColor>> {
    prop_oneof![
        1 => Just(None),
        2 => (0u8..16).prop_map(|idx| Some(AnsiColor::Indexed(idx))),
        2 => (any::<u8>(), any::<u8>(), any::<u8>()).prop_map(|(r, g, b)| Some(AnsiColor::Rgb(r, g, b))),
    ]
}

fn passthrough_cell_strategy() -> impl Strategy<Value = PassthroughCell> {
    (
        prop::sample::select(vec![
            "".to_string(),
            " ".to_string(),
            "x".to_string(),
            "9".to_string(),
            "你".to_string(),
            "🚀".to_string(),
            "e\u{0301}".to_string(),
            "\u{2764}\u{fe0f}".to_string(),
        ]),
        ansi_color_strategy(),
        ansi_color_strategy(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(ch, fg, bg, bold, dim, italic, underline, strikethrough, reverse)| {
                PassthroughCell {
                    ch,
                    fg,
                    bg,
                    bold,
                    dim,
                    italic,
                    underline,
                    strikethrough,
                    reverse,
                }
            },
        )
}

fn passthrough_grid_strategy() -> impl Strategy<Value = PassthroughGrid> {
    (0u16..=6, 0u16..=10).prop_flat_map(|(rows, cols)| {
        let len = (rows as usize) * (cols as usize);
        (
            Just(rows),
            Just(cols),
            prop::collection::vec(passthrough_cell_strategy(), len..=len),
            (0u16..=8, 0u16..=12, any::<bool>()),
        )
            .prop_map(|(rows, cols, cells, cursor)| PassthroughGrid {
                rows,
                cols,
                cursor,
                cells,
            })
    })
}

#[derive(Debug, Clone)]
enum RenderOp {
    Nvim(CompositedScreen),
    Passthrough(PassthroughGrid),
    Invalidate,
}

fn render_op_strategy() -> impl Strategy<Value = RenderOp> {
    prop_oneof![
        4 => composited_screen_strategy().prop_map(RenderOp::Nvim),
        3 => passthrough_grid_strategy().prop_map(RenderOp::Passthrough),
        1 => Just(RenderOp::Invalidate),
    ]
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    #[test]
    fn terminal_renderer_arbitrary_diff_and_invalidation_invariants(
        ops in prop::collection::vec(render_op_strategy(), 1..=24),
    ) {
        let mut renderer = TerminalRenderer::new();
        let mut out = Vec::new();

        for op in &ops {
            out.clear();
            match op {
                RenderOp::Invalidate => {
                    renderer.invalidate();
                }
                RenderOp::Nvim(screen) => {
                    renderer.render_nvim(&mut out, screen).unwrap();
                    let first_text = std::str::from_utf8(&out)
                        .expect("render_nvim must always emit valid UTF-8")
                        .to_string();

                    if screen.rows == 0 || screen.cols == 0 {
                        prop_assert!(first_text.is_empty());
                        continue;
                    }

                    // Identical consecutive frame without invalidate must emit a minimal diff.
                    out.clear();
                    renderer.render_nvim(&mut out, screen).unwrap();
                    let noop_text = std::str::from_utf8(&out)
                        .expect("noop render_nvim must emit valid UTF-8")
                        .to_string();
                    prop_assert!(
                        !noop_text.contains("\x1b[2J"),
                        "identical consecutive frame must not clear screen: {noop_text:?}"
                    );
                    prop_assert!(
                        !noop_text.contains("\x1b[38;2;") && !noop_text.contains("\x1b[48;2;"),
                        "identical consecutive frame must not emit cell RGB writes: {noop_text:?}"
                    );

                    // Invalidating forces a clean full redraw matching a fresh renderer byte-for-byte.
                    renderer.invalidate();
                    out.clear();
                    renderer.render_nvim(&mut out, screen).unwrap();
                    let full_text = std::str::from_utf8(&out)
                        .expect("invalidated render_nvim must emit valid UTF-8")
                        .to_string();
                    prop_assert!(
                        full_text.contains("\x1b[2J"),
                        "invalidated frame must emit Clear::All"
                    );
                    prop_assert!(
                        noop_text.len() < full_text.len(),
                        "noop diff ({}) must be strictly smaller than invalidated full redraw ({})",
                        noop_text.len(),
                        full_text.len()
                    );

                    let mut fresh = TerminalRenderer::new();
                    let mut fresh_out = Vec::new();
                    fresh.render_nvim(&mut fresh_out, screen).unwrap();
                    prop_assert_eq!(full_text.as_bytes(), fresh_out.as_slice());
                }
                RenderOp::Passthrough(grid) => {
                    renderer.render_passthrough(&mut out, grid).unwrap();
                    let first_text = std::str::from_utf8(&out)
                        .expect("render_passthrough must always emit valid UTF-8")
                        .to_string();

                    let lines = grid.to_lines();
                    if grid.cols == 0 {
                        prop_assert!(lines.is_empty());
                    } else {
                        prop_assert_eq!(lines.len(), grid.rows as usize);
                        for line in &lines {
                            prop_assert!(!line.ends_with(' '));
                        }
                    }

                    if grid.rows == 0 || grid.cols == 0 {
                        prop_assert!(first_text.is_empty());
                        continue;
                    }

                    out.clear();
                    renderer.render_passthrough(&mut out, grid).unwrap();
                    let noop_text = std::str::from_utf8(&out)
                        .expect("noop render_passthrough must emit valid UTF-8")
                        .to_string();
                    prop_assert!(!noop_text.contains("\x1b[2J"));
                    prop_assert!(
                        !noop_text.contains("\x1b[38;2;")
                            && !noop_text.contains("\x1b[48;2;")
                            && !noop_text.contains("\x1b[38;5;")
                            && !noop_text.contains("\x1b[48;5;")
                    );

                    renderer.invalidate();
                    out.clear();
                    renderer.render_passthrough(&mut out, grid).unwrap();
                    let full_text = std::str::from_utf8(&out)
                        .expect("invalidated render_passthrough must emit valid UTF-8")
                        .to_string();
                    prop_assert!(full_text.contains("\x1b[2J"));
                    prop_assert!(noop_text.len() < full_text.len());
                }
            }
        }
    }
}

// ============================================================================
// Property 4: HistoryStore — dedup, per-session step/draft, JSONL persistence
// ============================================================================

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unique_temp_history_path() -> (TempDirGuard, PathBuf) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "nvsh_proptest_hist_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    ));
    let file = dir.join("history.jsonl");
    (TempDirGuard(dir), file)
}

fn history_cmd_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::sample::select(vec![
            "echo one".to_string(),
            "ls -la".to_string(),
            "git status".to_string(),
            "if true; then\n  echo \"hi \\\\ world\"\nfi".to_string(),
            "printf 'a\tb\rc\n'".to_string(),
            "".to_string(),
            "   \t\n  ".to_string(),
            "\u{00A0}  ".to_string(),
            "  leading and trailing  ".to_string(),
            "\"quoted\" and \\\"escaped\\\"".to_string(),
            "ctrl\u{0000}\u{0008}\u{000C}\u{001B}\u{001F}end".to_string(),
            "你好 🚀 世界".to_string(),
        ]),
        ".*",
    ]
}

#[derive(Debug, Clone)]
enum HistoryOp {
    Push {
        sid: u64,
        cmd: String,
    },
    Step {
        sid: u64,
        delta: i32,
        draft: String,
    },
    ReplaceAll {
        entries: Vec<String>,
    },
}

fn history_op_strategy() -> impl Strategy<Value = HistoryOp> {
    prop_oneof![
        5 => (1u64..=3, history_cmd_strategy()).prop_map(|(sid, cmd)| HistoryOp::Push { sid, cmd }),
        3 => (1u64..=3, -4i32..=4, history_cmd_strategy())
            .prop_map(|(sid, delta, draft)| HistoryOp::Step { sid, delta, draft }),
        1 => prop::collection::vec(history_cmd_strategy(), 0..=8)
            .prop_map(|entries| HistoryOp::ReplaceAll { entries }),
    ]
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    #[test]
    fn history_store_step_dedup_and_persistence_invariants(
        ops in prop::collection::vec(history_op_strategy(), 1..=40),
        draft_a in history_cmd_strategy(),
        draft_b in history_cmd_strategy(),
    ) {
        let (_guard, path) = unique_temp_history_path();
        let store = HistoryStore::new(Some(path.clone()));
        let mut used_replace_all = false;

        for op in &ops {
            match op {
                HistoryOp::Push { sid, cmd } => {
                    let prev_last = store.entries().last().cloned();
                    let prev_len = store.entries().len();
                    store.push(*sid, cmd.clone());

                    if cmd.trim().is_empty() {
                        prop_assert_eq!(store.entries().len(), prev_len);
                    } else if prev_last.as_deref() == Some(cmd.as_str()) {
                        prop_assert_eq!(
                            store.entries().len(),
                            prev_len,
                            "consecutive duplicate push must be deduplicated"
                        );
                    } else {
                        prop_assert_eq!(store.entries().len(), prev_len + 1);
                        let last_entry = store.entries().last().cloned();
        prop_assert_eq!(last_entry.as_deref(), Some(cmd.as_str()));
                    }
                }
                HistoryOp::Step { sid, delta, draft } => {
                    let _ = store.step(*sid, *delta, draft);
                }
                HistoryOp::ReplaceAll { entries } => {
                    used_replace_all = true;
                    store.replace_all(entries.clone());
                }
            }

            // Never stores empty or whitespace-only entries.
            for entry in store.entries() {
                prop_assert!(
                    !entry.trim().is_empty(),
                    "HistoryStore stored empty/whitespace entry: {entry:?}"
                );
            }

            // Without History Buffer replace_all overrides, push-only history never has consecutive duplicates.
            if !used_replace_all {
                for pair in store.entries().windows(2) {
                    prop_assert_ne!(
                        &pair[0],
                        &pair[1],
                        "HistoryStore contains consecutive duplicate entries"
                    );
                }
            }
        }

        // Disk JSONL persistence round-trip preserves entries() 100% verbatim.
        let probe_store = HistoryStore::new(Some(path.clone()));
        prop_assert_eq!(
            probe_store.entries(),
            store.entries(),
            "JSONL disk reload diverged from in-memory HistoryStore entries"
        );

        // Independent per-session step up (-1) and back down (+1) restores exact draft
        // without corrupting another session's cursor.
        if !probe_store.entries().is_empty() {
            let newest = probe_store.entries().last().unwrap().clone();
            prop_assert_eq!(probe_store.step(10, -1, &draft_a), newest.clone());
            prop_assert_eq!(probe_store.step(20, -1, &draft_b), newest);
            let _ = probe_store.step(20, -1, "ignored_b");
            prop_assert_eq!(probe_store.step(10, 1, "ignored_a"), draft_a);

            let mut returned_b = String::new();
            for _ in 0..=probe_store.entries().len() {
                returned_b = probe_store.step(20, 1, "ignored_b2");
                if returned_b == draft_b {
                    break;
                }
            }
            prop_assert_eq!(returned_b, draft_b);
        } else {
            prop_assert_eq!(probe_store.step(10, -1, &draft_a), draft_a.clone());
            prop_assert_eq!(probe_store.step(10, 1, &draft_a), draft_a);
        }
    }
}

// ============================================================================
// Property 5: Prompt LSP — UTF-8 char boundaries, line/col bounds, panic-freedom
// ============================================================================

struct LspHarness {
    rt: tokio::runtime::Runtime,
    shell: Shell<DefaultShellExtensions>,
    _tmp_dir: TempDirGuard,
}

impl LspHarness {
    fn new() -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime for LSP proptest");
        let (guard, path) = unique_temp_history_path();
        let dir = path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        let shell = rt.block_on(async {
            let mut sh = Shell::builder()
                .interactive(true)
                .rc(RcLoadBehavior::Skip)
                .profile(ProfileLoadBehavior::Skip)
                .default_builtins(BuiltinSet::BashMode)
                .build()
                .await
                .expect("build brush shell");
            sh.set_working_dir(&dir).unwrap();
            let params = sh.default_exec_params();
            let src = brush_core::SourceInfo::from("proptest-setup");
            let _ = sh
                .run_string(
                    "export NVSH_PROP_VAR=val123; alias nvsh_prop_al='echo ok'; nvsh_prop_fn() { echo hi; }",
                    &src,
                    &params,
                )
                .await;
            sh
        });
        Self {
            rt,
            shell,
            _tmp_dir: guard,
        }
    }
}

thread_local! {
    static LSP_HARNESS: RefCell<LspHarness> = RefCell::new(LspHarness::new());
}

fn split_prompt_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn check_span_bounds(
    lines: &[&str],
    start_line: usize,
    start_col: usize,
    end_line: usize,
    end_col: usize,
    ctx: &str,
) -> Result<(), TestCaseError> {
    prop_assert!(
        start_line < lines.len(),
        "{ctx}: start_line {start_line} >= line_count {}",
        lines.len()
    );
    prop_assert!(
        end_line < lines.len(),
        "{ctx}: end_line {end_line} >= line_count {}",
        lines.len()
    );
    prop_assert!(
        (start_line, start_col) <= (end_line, end_col),
        "{ctx}: inverted span ({start_line},{start_col})..({end_line},{end_col})"
    );
    let sline = lines[start_line];
    let eline = lines[end_line];
    prop_assert!(
        start_col <= sline.len(),
        "{ctx}: start_col {start_col} > line len {} in {sline:?}",
        sline.len()
    );
    prop_assert!(
        end_col <= eline.len(),
        "{ctx}: end_col {end_col} > line len {} in {eline:?}",
        eline.len()
    );
    prop_assert!(
        sline.is_char_boundary(start_col),
        "{ctx}: start_col {start_col} not UTF-8 boundary in {sline:?}"
    );
    prop_assert!(
        eline.is_char_boundary(end_col),
        "{ctx}: end_col {end_col} not UTF-8 boundary in {eline:?}"
    );
    Ok(())
}

fn apply_single_line_edits(text: &str, edits: &[PromptTextEdit]) -> String {
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    let mut sorted = edits.to_vec();
    sorted.sort_by(|a, b| {
        b.start_line
            .cmp(&a.start_line)
            .then_with(|| b.start_col.cmp(&a.start_col))
    });
    for edit in sorted {
        assert_eq!(edit.start_line, edit.end_line);
        lines[edit.start_line].replace_range(edit.start_col..edit.end_col, &edit.new_text);
    }
    lines.join("\n")
}

fn bash_fragment_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::sample::select(vec![
            "if true; then\n".to_string(),
            "elif false; then\n".to_string(),
            "else\n".to_string(),
            "fi\n".to_string(),
            "for x in 1 2; do\n".to_string(),
            "while true; do\n".to_string(),
            "done\n".to_string(),
            "case $x in\n".to_string(),
            "a|b)\n".to_string(),
            ";;\n".to_string(),
            "esac\n".to_string(),
            "foo() {\n".to_string(),
            "}\n".to_string(),
            "(\n".to_string(),
            ")\n".to_string(),
            "echo \"你好\" | ".to_string(),
            "echo '$NVSH_PROP_VAR'\n".to_string(),
            "echo ${NVSH_PROP_VAR}\n".to_string(),
            "echo ${#NVSH_PROP_VAR} ${!NVSH_PROP_VAR}\n".to_string(),
            "echo \\$NVSH_PROP_VAR \\\\$NVSH_PROP_VAR\n".to_string(),
            "echo $你好 ${你好}\n".to_string(),
            "cat <<EOF\nbody\nEOF\n".to_string(),
            "cat <<-EOF\n\tbody\nEOF\n".to_string(),
            "echo $'a\nb'\n".to_string(),
            "echo \"unclosed\n".to_string(),
            "echo 'unclosed\n".to_string(),
            "echo a \\\n".to_string(),
            "  # comment 🚀\n".to_string(),
            "unknown_cmd_xyz arg\n".to_string(),
            "你好_missing_cmd arg\n".to_string(),
            "nvsh_prop_al ".to_string(),
            "nvsh_prop_fn ".to_string(),
            "  \t ".to_string(),
            ";;".to_string(),
            "(( 1 << 2 ))".to_string(),
            "\r\n".to_string(),
            "\r".to_string(),
            "你好世界".to_string(),
            "🚀".to_string(),
        ]),
        ".{0,16}",
    ]
}

fn prompt_text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(bash_fragment_strategy(), 0..=10).prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    #[test]
    fn prompt_lsp_pure_utf8_and_bounds_invariants(
        text in prompt_text_strategy(),
        line in 0usize..=16,
        col in 0usize..=64,
        ch in prop::sample::select(vec!["\n", "i", "e", "c", "}", ")", " ", "中"]),
        tab_size in 0usize..=8,
        insert_spaces in any::<bool>(),
    ) {
        let lines = split_prompt_lines(&text);

        LSP_HARNESS.with(|cell| -> Result<(), TestCaseError> {
            let harness = cell.borrow();

            // 1. format_prompt: valid bounds, distinct lines, safe application, idempotent.
            let fmt_edits = format_prompt(&harness.shell, &text, tab_size, insert_spaces);
            let mut seen_lines = HashSet::new();
            for edit in &fmt_edits {
                prop_assert_eq!(edit.start_line, edit.end_line);
                prop_assert!(
                    seen_lines.insert(edit.start_line),
                    "duplicate format edit on line {}",
                    edit.start_line
                );
                check_span_bounds(
                    &lines,
                    edit.start_line,
                    edit.start_col,
                    edit.end_line,
                    edit.end_col,
                    "format_prompt",
                )?;
            }
            let formatted = apply_single_line_edits(&text, &fmt_edits);
            let second_pass = format_prompt(&harness.shell, &formatted, tab_size, insert_spaces);
            prop_assert!(
                second_pass.is_empty(),
                "format_prompt must be idempotent; second pass emitted {second_pass:?} for {formatted:?} (original {text:?})"
            );

            // 2. on_type_format_prompt: valid bounds and targets only `line`.
            let otf_edits =
                on_type_format_prompt(&harness.shell, &text, line, col, ch, tab_size, insert_spaces);
            for edit in &otf_edits {
                prop_assert_eq!(edit.start_line, line);
                prop_assert_eq!(edit.end_line, line);
                check_span_bounds(
                    &lines,
                    edit.start_line,
                    edit.start_col,
                    edit.end_line,
                    edit.end_col,
                    "on_type_format_prompt",
                )?;
            }

            // 3. diagnose_prompt: valid UTF-8 bounds and severity/source metadata.
            let diags = diagnose_prompt(&harness.shell, &text, line, col);
            for diag in &diags {
                check_span_bounds(
                    &lines,
                    diag.start_line,
                    diag.start_col,
                    diag.end_line,
                    diag.end_col,
                    "diagnose_prompt",
                )?;
                prop_assert!(
                    diag.severity == SEVERITY_ERROR || diag.severity == SEVERITY_WARNING,
                    "unexpected severity {}",
                    diag.severity
                );
                prop_assert_eq!(diag.source, "nvsh");
                prop_assert!(!diag.message.is_empty());
            }

            // 4. hover_prompt: valid UTF-8 bounds and non-empty markdown when present.
            if let Some(hover) = hover_prompt(&harness.shell, &text, line, col) {
                check_span_bounds(
                    &lines,
                    hover.start_line,
                    hover.start_col,
                    hover.end_line,
                    hover.end_col,
                    "hover_prompt",
                )?;
                prop_assert!(!hover.markdown.is_empty());
            }

            Ok(())
        })?;
    }
}

proptest! {
    #![proptest_config(proptest_cfg(64))]

    #[test]
    fn prompt_lsp_complete_utf8_and_bounds_invariants(
        text in prompt_text_strategy(),
        line in 0usize..=16,
        col in 0usize..=64,
    ) {
        let lines = split_prompt_lines(&text);
        LSP_HARNESS.with(|cell| -> Result<(), TestCaseError> {
            let mut harness = cell.borrow_mut();
            let LspHarness { rt, shell, .. } = &mut *harness;
            let items = rt.block_on(complete_prompt(shell, &text, line, col));
            for item in &items {
                check_span_bounds(
                    &lines,
                    item.line,
                    item.start_col,
                    item.line,
                    item.end_col,
                    "complete_prompt",
                )?;
            }
            Ok(())
        })?;
    }

    #[test]
    fn prompt_lsp_semantic_tokens_utf8_and_bounds_invariants(
        text in prompt_text_strategy(),
        cursor_line in prop::option::of(0usize..=16),
        cursor_col in prop::option::of(0usize..=64),
    ) {
        let lines = split_prompt_lines(&text);
        LSP_HARNESS.with(|cell| -> Result<(), TestCaseError> {
            let harness = cell.borrow();
            let LspHarness { shell, .. } = &*harness;
            let tokens = nvsh::shell::lsp::semantic_tokens_prompt(
                shell,
                &text,
                cursor_line,
                cursor_col,
            );
            let mut prev: Option<(usize, usize, usize)> = None;
            for tok in &tokens {
                prop_assert!(tok.length > 0, "semantic token length must be > 0: {:?}", tok);
                check_span_bounds(
                    &lines,
                    tok.line,
                    tok.start_col,
                    tok.line,
                    tok.start_col + tok.length,
                    "semantic_tokens_prompt",
                )?;
                if let Some((pl, ps, pl_len)) = prev {
                    prop_assert!(
                        tok.line > pl || (tok.line == pl && tok.start_col >= ps + pl_len),
                        "semantic tokens must be sorted and non-overlapping: prev={:?} cur={:?}",
                        (pl, ps, pl_len),
                        tok
                    );
                }
                prev = Some((tok.line, tok.start_col, tok.length));
            }
            Ok(())
        })?;
    }
}
