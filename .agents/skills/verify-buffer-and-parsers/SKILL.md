---
name: verify-buffer-and-parsers
description: Verify nvsh ANSI parsing, ext_linegrid compositing, terminal diff rendering, history persistence, Prompt LSP UTF-8/bounds safety (proptest), and buffer-block structure (TLA+ BufferBlocks). Use when changing src/shell/ansi.rs, src/nvim/grid.rs, src/render/mod.rs, src/shell/pty.rs, src/session.rs (HistoryStore), src/shell/lsp.rs, or buffer-block logic in lua/nvsh_bridge.lua.
---

# Verify Buffer and Parsers

Verifies nvsh's core data-structure and parser invariants directly against the real Rust code using `proptest` (`tests/property_invariants.rs`), paired with exhaustive TLA+/TLC model checking of Session Buffer block layout in `specs/BufferBlocks.tla` (`scripts/verify-buffer-blocks.sh`, `tla2tools.jar` v1.8.0).

## Why These Tools

- **Generated-input verification (`proptest`) on real Rust code**: No Rust formal verifier (`kani` / `cargo-kani`) is installed in this environment. For byte-stream parsers, grid compositors, terminal diff renderers, JSONL encoders, and bash LSP offset calculations, testing the real Rust implementations directly with generated inputs avoids model drift while probing edge cases (multibyte UTF-8 chunk splits, malformed CSI sequences, negative float anchors, arbitrary edit sequences) that hand-written unit tests miss.
- **TLA+/TLC for Session Buffer block transitions (`specs/BufferBlocks.tla`)**: Exhaustively checks discrete interleavings of Execution, Output Block, Active Prompt, and Background Job (`cmd &`) mutations in `lua/nvsh_bridge.lua`. Read every TLC result for `BufferBlocks.tla` with the `/statechart` skill.

## Coverage Record

- **Sync commit**: `0fe201549bfd11fe67a3f074fa7f70ca12ef5a37`
- **Covered files and functions**:
  - `src/shell/ansi.rs`: `AnsiParser::new`, `AnsiParser::feed`, `AnsiParser::flush_partial`, `AnsiParser::discard_partial` (and underlying `vte::Parser` v0.15.0)
  - `src/nvim/grid.rs`: `GridState::apply_redraw`, `GridState::composite`, `GridState::size`
  - `src/render/mod.rs`: `TerminalRenderer::render_nvim`, `TerminalRenderer::render_passthrough`, `TerminalRenderer::invalidate`
  - `src/shell/pty.rs`: `PassthroughGrid::to_lines`
  - `src/session.rs`: `HistoryStore::new`, `HistoryStore::push`, `HistoryStore::step`, `HistoryStore::replace_all`, `HistoryStore::entries`
  - `src/shell/lsp.rs`: `format_prompt`, `on_type_format_prompt`, `diagnose_prompt`, `hover_prompt`, `complete_prompt`
  - `lua/nvsh_bridge.lua` (`specs/BufferBlocks.tla`): `get_block_range`, `set_block_marks`, `sync_active_prompt_end`, `in_readonly_zone`, `create_prompt_at_bottom`, `remove_block_at`, `submit_text_as_new_block`, `handle_enter_in_prompt`, `handle_normal_enter`, `insert_newline_in_prompt`, `clear_session_buffer`, Normal `dd` / Visual delete + `TextChanged` recovery, `_G.nvsh_bridge.append_output`, `_G.nvsh_bridge.mark_backgrounded`, `_G.nvsh_bridge.finish_command`, `_G.nvsh_bridge.insert_snapshot`, `_G.nvsh_bridge.insert_rc_output`

## Properties Checked

### Rust Generated-Input Properties (`tests/property_invariants.rs`)

- **`ansi_parser_arbitrary_bytes_span_invariants`**: On arbitrary UTF-8, invalid bytes, SGR/CSI sequences, and arbitrary chunk splits, `AnsiParser` never panics and every emitted `OutputLine` span is non-empty, non-default, strictly ordered, in bounds, and aligned to UTF-8 character boundaries. *Harm if broken*: Neovim highlight extmarks error out or corrupt multibyte command output.
- **`ansi_parser_arbitrary_bytes_and_chunking_invariants`**: Feeding the same raw byte stream to `AnsiParser` in one chunk versus any 2-chunk or multi-chunk split yields identical completed and flushed `OutputLine`s (text and spans). *Harm if broken*: kernel PTY read boundaries silently drop characters, merge lines, or alter ANSI highlight spans.
- **`grid_state_arbitrary_redraw_and_float_compositing_invariants`**: Any sequence of Neovim redraw events (`grid_resize`, `grid_clear`, `grid_line`, `grid_scroll`, `win_pos`, `win_float_pos`, `win_hide`, `win_close`, `grid_destroy`, `msg_set_pos`, `grid_cursor_goto`, `hl_attr_define`, `default_colors_set`, `mode_change`, `flush`) never panics, always composites `rows * cols` cells matching `size()`, and keeps any visible cursor strictly within screen bounds. *Harm if broken*: UI panics or paints misaligned cells and out-of-bounds cursors during splits or floating popups.
- **`grid_state_higher_zindex_float_always_wins_overlap`**: For any two overlapping visible floating windows regardless of placement order or anchor (`NW`/`NE`/`SW`/`SE`), the higher-`zindex` float overwrites the lower-`zindex` float on every shared on-screen cell, and hiding it reveals the lower float. *Harm if broken*: completion popups, hover windows, or message bars disappear underneath lower-zindex floats.
- **`terminal_renderer_arbitrary_diff_and_invalidation_invariants`**: Any sequence of `CompositedScreen`, `PassthroughGrid`, and `invalidate()` calls never panics, always writes valid UTF-8, omits full-screen clears and RGB cell writes on identical consecutive frames, and forces a full redraw matching a fresh renderer byte-for-byte after `invalidate()`. *Harm if broken*: terminal output emits invalid bytes, flickers on idle frames, or retains stale cells after switching modes.
- **`history_store_step_dedup_and_persistence_invariants`**: Across multi-session `push`, `step`, `replace_all`, and JSONL disk reload, `HistoryStore` never stores empty/whitespace-only entries, deduplicates consecutive `push` entries, restores each session's exact draft across `step(-1)` / `step(+1)` without disturbing other sessions' cursors, and round-trips all entries verbatim through JSONL on disk. *Harm if broken*: restart corrupts multiline/quoted commands, drops unsent drafts, or mixes history cursors between sessions.
- **`prompt_lsp_pure_utf8_and_bounds_invariants`**: On arbitrary bash and multibyte UTF-8 prompts and arbitrary `(line, col)` coordinates, `format_prompt`, `on_type_format_prompt`, `diagnose_prompt`, and `hover_prompt` never panic, return only in-bounds lines and UTF-8 character-boundary byte columns, and `format_prompt` is idempotent. *Harm if broken*: Active Prompt formatting, diagnostics, or hover crash Neovim or slice inside multibyte characters.
- **`prompt_lsp_complete_utf8_and_bounds_invariants`**: On arbitrary bash and multibyte UTF-8 prompts and arbitrary `(line, col)` coordinates, `complete_prompt` never panics and every returned `PromptCompletionItem` has an in-bounds line and valid UTF-8 character-boundary `[start_col, end_col]` range. *Harm if broken*: completion insertion corrupts UTF-8 text or errors inside Neovim's LSP client.

### TLA+ Buffer-Block Invariants (`specs/BufferBlocks.tla`)

- **`BlocksStrictlyPartitionBuffer`**: Every block covers a non-empty valid row range, adjacent blocks are contiguous (`blocks[i].end + 1 = blocks[i+1].start`), and blocks span rows `0..buffer_line_count - 1`. *Harm if broken*: text objects, folds, and read-only guards see gaps, overlaps, or out-of-range extmarks.
- **`ActivePromptAlwaysLastWhenIdle`**: Whenever the session is `Idle` with a live `active_prompt_id`, the Active Prompt exists as the last block in `blocks`. *Harm if broken*: the Active Prompt becomes read-only or trapped above historical Executions.
- **`AtMostOneActivePrompt`**: At most one block has `kind = "prompt"`, and it matches `active_prompt_id`. *Harm if broken*: duplicate or orphaned prompts accept stray edits or fail to submit.
- **`ReadOnlyHistoryDisjointFromActivePrompt`**: Every historical block (`"command"`, `"output"`, `"blank"`) ends strictly above `active_prompt.start`. *Harm if broken*: historical or background output lands inside or below the Active Prompt, breaking read-only isolation.

## Step 1 — Check Whether Your Change Touches Verified Code

Run:

```bash
git diff 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37 -- \
  src/shell/ansi.rs src/nvim/grid.rs src/render/mod.rs \
  src/shell/pty.rs src/session.rs src/shell/lsp.rs lua/nvsh_bridge.lua
```

If the diff is empty and the working tree has no edits in those files, the checks already describe the code at the sync commit; run Step 2 only if you want a baseline check.

If any covered Rust function changed its contract or added new event/syntax forms, extend the generators or assertions in `tests/property_invariants.rs` before running Step 2. If any covered Lua function changed, update `specs/BufferBlocks.tla` first so every TLA+ action matches `lua/nvsh_bridge.lua` 1-to-1.

## Step 2 — Run the Checks

Run both the TLA+ buffer-block check and the Rust `proptest` suite:

```bash
./scripts/verify-buffer-and-parsers.sh
```

Run only the Rust generated-input properties:

```bash
./scripts/verify-buffer-and-parsers.sh --proptest-only
```

Run only the TLA+ buffer-block model check (or a single TLA+ invariant):

```bash
./scripts/verify-buffer-and-parsers.sh --blocks-only
./scripts/verify-buffer-blocks.sh --invariant BlocksStrictlyPartitionBuffer
```

Run a deeper case count or a single Rust property with shrunk counterexample output:

```bash
PROPTEST_CASES=1000 ./scripts/verify-buffer-and-parsers.sh --proptest-only
cargo test --test property_invariants ansi_parser_arbitrary_bytes_and_chunking_invariants -- --nocapture
```

Lint the property suite before finishing:

```bash
cargo clippy --test property_invariants -- -D warnings
```

Read every `BufferBlocks.tla` TLC result with the `/statechart` skill. When TLC reports a violation, `/statechart` shows the shortest counterexample path in plain words; when a check passes, `/statechart` draws the state-transition chart.

## Step 3 — Triage Failures (Real Bug vs Generator/Model Error)

For `proptest` failures, read the `minimal failing input` and walk the exact call path in the covered Rust file. For TLC failures, walk the trace state by state against `lua/nvsh_bridge.lua`:

1. **Real bug**: the counterexample is reachable/valid in real code and violates the promised invariant. Report the finding with the minimal counterexample in the code's words. Never weaken an invariant or filter out valid failing inputs to force a pass.
2. **Test/generator or model error**: the test violated a documented API precondition or the TLA+ action omitted a guard present in `lua/nvsh_bridge.lua`. Fix the test/model and rerun Step 2.

### Known Baseline at Sync Commit `0fe2015`

#### Rust `proptest` (`tests/property_invariants.rs`)

All nine generated-input properties **PASS** (`PROPTEST_CASES=256` sync / `64` async):

- `ansi_parser_arbitrary_bytes_span_invariants`: **PASS**
- `ansi_parser_arbitrary_bytes_and_chunking_invariants`: **PASS** (`AnsiParser` buffers trailing 1–3 incomplete valid UTF-8 prefix bytes across `feed` calls so `vte 0.15.0`'s `advance_partial_utf8` never drops ASCII bytes or leaks C1 controls)
- `grid_state_arbitrary_redraw_and_float_compositing_invariants`: **PASS**
- `grid_state_higher_zindex_float_always_wins_overlap`: **PASS**
- `terminal_renderer_arbitrary_diff_and_invalidation_invariants`: **PASS**
- `history_store_step_dedup_and_persistence_invariants`: **PASS**
- `prompt_lsp_pure_utf8_and_bounds_invariants`: **PASS**
- `prompt_lsp_complete_utf8_and_bounds_invariants`: **PASS**
- `prompt_lsp_semantic_tokens_utf8_and_bounds_invariants`: **PASS**

#### TLA+ `BufferBlocks.tla` (`scripts/verify-buffer-blocks.sh`)

All four invariants **PASS** (1,114,211 states generated, 143,642 distinct states, including `InsertRcOutput` and `Idle` guards on `SubmitFromPrompt` and `ClearSessionBuffer`):

- `BlocksStrictlyPartitionBuffer`: **PASS**
- `ActivePromptAlwaysLastWhenIdle`: **PASS** (`submit_text_as_new_block(..., nil)` unconditionally removes Active Prompt and stashes any non-empty draft for restoration at the bottom)
- `AtMostOneActivePrompt`: **PASS**
- `ReadOnlyHistoryDisjointFromActivePrompt`: **PASS**

Any failure in these checks indicates a regression introduced by the change under review (or a generator/model mismatch to triage above).

## Step 4 — Advance the Sync Commit

Move the **Sync commit** in `Coverage Record` (and the header comment of `specs/BufferBlocks.tla`) forward **only after**:

1. Every modified function in the covered files is confirmed to match `tests/property_invariants.rs` and `specs/BufferBlocks.tla`.
2. `./scripts/verify-buffer-and-parsers.sh` and `cargo clippy --test property_invariants -- -D warnings` have been run on the final diff and every pass or known finding matches expectation.

## Scope, Bounds, and Non-Goals

- **Method limits**:
  - `proptest` checks randomized generated cases (default 256 cases per sync property, 64 cases for async `complete_prompt`, overridable via `PROPTEST_CASES`) with shrinking; a pass increases confidence across wide input shapes but is not an unbounded proof over all inputs.
  - TLC checks `BufferBlocks.tla` exhaustively within `MaxCmds = 2`, `MaxLines = 8`, `MaxPromptLines = 2`.
- **Generator bounds**:
  - `AnsiParser`: streams of 0..=40 mixed ASCII, multibyte UTF-8, raw arbitrary bytes, C0 controls, and SGR/CSI sequences; all 2-chunk cuts plus multi-chunk splits of 0..=12 bytes.
  - `GridState`: grid IDs `1..=5`, dimensions `0..=14 x 0..=10`, scroll deltas `-16..=16`, cell repeats `0..=6`, float offsets `-6..=16`, zindex `-50..=300`. Synthetic extreme integers outside terminal dimensions (such as `i64::MIN` in `Grid::scroll` where `-rows` overflows in debug builds, or `u64::MAX` repeats/dimensions) are outside bounds.
  - `TerminalRenderer`: frames up to `6 x 10` cells rendered into an in-memory `Vec<u8>`.
  - `HistoryStore`: 1..=40 ops across sessions `1..=3` persisted to a temporary JSONL file. `replace_all` intentionally preserves user-curated History Buffer edits after filtering blank lines (consecutive deduplication applies to `push`).
  - `PromptLSP`: bash/UTF-8 prompts of 0..=10 fragments evaluated against a single non-rc `brush_core::Shell` in an isolated temp directory; checks panic-freedom, line/column bounds, UTF-8 char boundaries, and `format_prompt` idempotency.
- **Not covered**: Multi-session focus/passthrough/lifecycle concurrency (covered by `verify-session-protocol`), PTY session leader process-group and fd handoff (`src/shell/pty_leader.rs`), real `nvim --embed` MsgPack RPC transport, terminal emulator visual rendering parity, and full POSIX execution semantics.
