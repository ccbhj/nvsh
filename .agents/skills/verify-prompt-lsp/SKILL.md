---
name: verify-prompt-lsp
description: Verify nvsh Active Prompt LSP async protocol across Neovim Lua, AppRuntime, and ShellEngine with TLA+/TLC. Use when changing nvsh_lsp request/response handling, diagnostics, formatting, on-type formatting, or prompt lifecycle cleanup in lua/nvsh_bridge.lua (start_session_lsp, lsp_response, request_prompt_diagnostics, request_lsp_on_type_format, clear_lsp_diagnostics, stop_session_lsp, submit_text_as_new_block, clear_session_buffer, cleanup_session, finish_command, insert_snapshot), src/app.rs (NvimIncoming::LspRequest, ShellEvent::LspResponse, FinishCommand), or src/shell/mod.rs (ShellRequest::Lsp in Idle vs Running).
---

# Verify Prompt LSP Protocol

Exhaustively checks every concurrent interleaving of Neovim in-process `nvsh_lsp` requests, buffer edits, session lifecycle transitions, `AppRuntime` routing, and `ShellEngine` execution against `specs/PromptLspProtocol.tla` using TLC (`tla2tools.jar` v1.8.0).

## Coverage Record

- **Sync commit**: `0fe201549bfd11fe67a3f074fa7f70ca12ef5a37`
- **Covered files and functions**:
  - `lua/nvsh_bridge.lua`: `start_session_lsp` (`nvsh_lsp` `request` and `notify` handlers including `$/cancelRequest`), `request_prompt_diagnostics`, `request_lsp_on_type_format`, `clear_lsp_diagnostics`, `stop_session_lsp`, `submit_text_as_new_block`, `clear_session_buffer`, `cleanup_session`, `_G.nvsh_bridge.finish_command`, `_G.nvsh_bridge.lsp_response`, `_G.nvsh_bridge.insert_snapshot`
  - `src/app.rs`: `AppRuntime::handle_nvim_batch` (`SubmitCommand`, `ClearBuffer`, `LspRequest`, `SessionDestroyed`), `AppRuntime::handle_shell_event` (`Finished`, `LspResponse`)
  - `src/shell/mod.rs`: `ShellEngine::run` (`ShellRequest::Execute`, `ShellRequest::Lsp` in Idle), `ShellEngine::execute_command` (`ShellRequest::Lsp` replying empty in Running, `ShellEvent::Finished`)

## Properties Checked

- **`ReadOnlyHistoryNeverMutatedByLsp`**: No LSP `TextEdit` (`format`, `rangeFormatting`, or `on_type_format`) is ever applied to a read-only historical block (`row < ps`) or while the session is in `Running` state or destroyed. *Harm if broken*: an async formatting response corrupts immutable command history or output lines above the Active Prompt.
- **`NoStaleOnTypeEditApplied`**: No `onTypeFormatting` edit is ever applied to a different Active Prompt (`ap_id` changed) or after a newer buffer `changedtick` or per-row `on_type_seq` superseded the prompt snapshot it was computed for. *Harm if broken*: a late indentation edit corrupts newly typed lines, wrongly indents closing tokens such as `fi`, or mutates a history command loaded via `<C-p>`.
- **`NoStaleFormatEditApplied`**: No `textDocument/formatting` (or `rangeFormatting`) edit is ever applied to a different Active Prompt (`ap_id` changed) or after a newer buffer `changedtick` superseded the prompt snapshot it was computed for. *Harm if broken*: an async `vim.lsp.buf.format({ async = true })` response double-indents edited lines or overwrites text the user typed while formatting was in flight.
- **`NoDiagnosticsPublishedWhileRunning`**: Whenever the session is in `Running` state (in Lua or `AppRuntime`) or destroyed, published diagnostics on the Session Buffer are empty. *Harm if broken*: stale red/yellow syntax squiggles remain stuck on frozen historical Executions after submission or close.
- **`PendingCallbacksClearedOnTransition`**: Whenever the session transitions out of `Idle` (`submit` / `destroy`) or advances to a new Active Prompt (`clear`), no stale pending LSP request from the previous Active Prompt remains unresolved in `sess.lsp.pending`. *Harm if broken*: Neovim LSP clients leak hanging requests or invoke callbacks against a dead or superseded prompt.

## Step 1 — Check Whether Your Change Touches Verified Code

Run:

```bash
git diff 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37 -- lua/nvsh_bridge.lua src/app.rs src/shell/mod.rs
```

If output is empty and the working tree has no edits in those three files, the model already matches the code at the sync commit; skip to Step 2 only if you want a baseline rerun.

If any covered function changed, update `specs/PromptLspProtocol.tla` first so every changed guard, state variable, or RPC message matches the real code 1-to-1. Keep every indivisible TLA+ action aligned to one indivisible step in code.

## Step 2 — Run the Checker

Run all five invariants independently (uses pinned `tla2tools.jar` v1.8.0 in `.cache/`, downloading and SHA256-verifying it on first run):

```bash
./scripts/verify-prompt-lsp.sh
```

To recheck one invariant quickly while iterating:

```bash
./scripts/verify-prompt-lsp.sh --invariant ReadOnlyHistoryNeverMutatedByLsp
```

To run all invariants together in one TLC invocation:

```bash
./scripts/verify-prompt-lsp.sh --combined
```

Read every TLC result with the `/statechart` skill. When TLC reports a violation, `/statechart` renders the shortest counterexample path in plain words; when a check passes, `/statechart` draws the state-transition chart.

## Step 3 — Triage Failures (Real Bug vs Modeling Error)

For every violated invariant, walk the TLC counterexample state by state and compare each transition against the cited lines in `lua/nvsh_bridge.lua`, `src/app.rs`, or `src/shell/mod.rs`:

1. **Real bug**: every step in the trace is reachable in the real code. Report the finding with the shortest path in the code's terms (`request_lsp_on_type_format`, `lsp_response`, `AppRuntime`, `ShellEngine`). Never weaken an invariant or hide the race in the model to force a pass.
2. **Modeling error**: a step in the trace bypasses a guard or ordering that the real code enforces. Tighten the TLA+ action to match the code and rerun Step 2.

### Known Baseline at Sync Commit `0fe2015`

- `ReadOnlyHistoryNeverMutatedByLsp`: **PASS** (1,703,967 states generated, 346,448 distinct states)
- `NoStaleOnTypeEditApplied`: **PASS** (1,703,967 states generated, 346,448 distinct states) — `request_lsp_on_type_format` enforces strict `changedtick == req_tick` (no leading-whitespace `elseif` fallback) and `_G.nvsh_bridge.lsp_response` rejects stale `"edits"` replies whose `entry.req_tick` does not match current buffer `changedtick`.
- `NoStaleFormatEditApplied`: **PASS** (1,703,967 states generated, 346,448 distinct states) — `textDocument/formatting` and `textDocument/rangeFormatting` capture `req_tick = vim.api.nvim_buf_get_changedtick(buf)` in `sess.lsp.pending[req_id]` and `_G.nvsh_bridge.lsp_response` returns `{}` without mutating the buffer if `changedtick` has advanced.
- `NoDiagnosticsPublishedWhileRunning`: **PASS** (1,703,967 states generated, 346,448 distinct states)
- `PendingCallbacksClearedOnTransition`: **PASS** (1,703,967 states generated, 346,448 distinct states)

Any failure in these five invariants indicates a regression introduced by the change under review (or a model/code mismatch to triage above).

## Step 4 — Advance the Sync Commit

Move the sync commit forward in BOTH this file (`Coverage Record`) and the header comment of `specs/PromptLspProtocol.tla` **only after**:

1. Every edited function in the covered files is confirmed to match `specs/PromptLspProtocol.tla` line-for-line.
2. `./scripts/verify-prompt-lsp.sh` has been executed on the final diff and every PASS/FAIL outcome matches expectation.

## Scope and Bounds

- **Bounds**: Single Session Buffer, `MaxPromptEpoch = 2`, `MaxReqId = 3`, `MaxQueueLen = 2` per FIFO channel (`nvim_to_app`, `shell_req_q`, `shell_to_app`, `app_to_nvim`), `MaxUserTick = 2` voluntary buffer edits (`MaxTick = MaxUserTick + MaxReqId = 5`), `MaxPs = 2` (starts at `buf_ps = 1` with frozen read-only history at row `0` and a 2-line Active Prompt at rows `1..2`).
- **Symmetry reduction**: `textDocument/completion` and `textDocument/hover` share identical protocol guards, pending-map lifecycle, Rust routing, and read-only response semantics, so both are modeled as method `"query"`.
- **Not covered**: Prompt LSP Rust lexer/parser/UTF-8 bounds safety (`src/shell/lsp.rs`, covered by `verify-buffer-and-parsers`), multi-session focus and Passthrough coordination (`verify-session-protocol`), persistent PTY session leader (`verify-pty-leader`), Neovim `vim.rpcrequest` / `vim.wait` internal re-entrancy (`vim.lsp.buf.format({ async = false })`), line-count shrinking (`el > pe`) beyond `buf_ps`, and liveness/fairness properties.
