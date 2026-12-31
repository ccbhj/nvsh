---
name: verify-session-protocol
description: Verify nvsh multi-session mode, focus, and lifecycle coordination with TLA+/TLC. Use when changing AppRuntime input or event routing (src/app.rs), SessionManager lifecycle (src/session.rs), ShellEngine passthrough or exit events (src/shell/mod.rs), or Lua session/focus/passthrough RPC hooks (lua/nvsh_bridge.lua).
---

# Verify Session Protocol

Exhaustively checks every concurrent interleaving of Neovim RPC notifications, ShellEngine events, and Passthrough keyboard input against `specs/SessionProtocol.tla` using TLC (`tla2tools.jar` v1.8.0).

## Coverage Record

- **Sync commit**: `0fe201549bfd11fe67a3f074fa7f70ca12ef5a37`
- **Covered files and functions**:
  - `src/app.rs`: `AppRuntime::handle_key`, `AppRuntime::handle_nvim_batch`, `AppRuntime::handle_shell_event`
  - `src/session.rs`: `SessionManager::create_session`, `SessionManager::destroy_session`
  - `src/shell/mod.rs`: `ShellEngine::run`, `ShellEngine::execute_command`, `OutputBridge::sync_passthrough`
  - `lua/nvsh_bridge.lua`: `create_session_buffer`, `BufEnter` (`nvsh_active_session`), `BufWipeout`/`BufDelete` (`cleanup_session`), Insert `<C-d>` EOF (`attach_session_buffer`), `close_exited_session`, `submit_text_as_new_block`, `map_insert_entry` (`nvsh_enter_passthrough`), `_G.nvsh_bridge.finish_command`

## Properties Checked

### Safety Invariants (`specs/SessionProtocol.cfg`, `Spec`)

- **`PassthroughTargetsLiveRunningSession`**: Whenever the screen is in Passthrough Mode for session `s`, session `s` exists in `SessionManager` and is in `Running` state. *Harm if broken*: keystrokes go into a dead or idle PTY while Neovim is hidden and unreachable.
- **`EscapeStateCleanInNvimMode`**: Whenever `AppMode` is `Nvim`, `PassthroughEscapeState` is `Idle`. *Harm if broken*: a stale `<C-\>` prefix corrupts the first key typed in a later Passthrough session or falsely escapes it.
- **`PassthroughMatchesActiveFocus`**: Whenever the screen is in Passthrough Mode for session `s`, `active_session_id` equals `Some(s)`. *Harm if broken*: a background session hijacks the screen and steals keystrokes while the user is focused on another Session Buffer or a File Buffer.
- **`ActiveSessionExists`**: Whenever `active_session_id` is `Some(s)`, session `s` exists in `SessionManager`. *Harm if broken*: `Ctrl+C` and focus-gated events target a destroyed ghost session.

### Temporal Liveness Properties (`specs/SessionProtocolLiveness.cfg`, `LivenessSpec`)

- **`SubmittedCommandEventuallySettles`**: Whenever a session enters `Running` in `AppRuntime` (`sessions[s] = "Running"`), it eventually returns to `"Idle"` or `"Absent"`. *Harm if broken*: a session stays stuck in `Running` forever and never restores an editable Active Prompt.
- **`PassthroughEventuallyExits`**: Whenever `AppMode` is `Passthrough(s)`, it eventually returns to `Nvim`. *Harm if broken*: the user is permanently trapped in raw Passthrough Mode after a command finishes or exits.
- **`ShellToAppEventuallyDrains`**: Whenever `shell_to_app` has queued `ShellEvent`s, the channel eventually drains to empty. *Harm if broken*: shell completion or mode-transition events remain stranded in `shell_event_rx` forever.

### Fairness Assumptions (`LivenessSpec`)

Fairness is placed **only** on system-progress actions and **never** on user or spontaneous actions (`NvimCreateSession`, `NvimSwitchFocus`, `NvimDestroySession`, `NvimCtrlDEof`, `NvimSubmitCommand`, `NvimRequestPassthrough`, `ShellEmitEnterPassthrough`, `KeyCtrlBackslash`, `KeyEscapeChordFinish`, `KeyOtherAfterCtrlBackslash`):

- Weak fairness (`WF_vars`) on `AppHandleNvimMsg`, `AppHandleShellEvent`, `NvimHandleFinishCommand`, `ShellStartExec(s)`, and `ShellEmitLeavePassthrough(s)`.
- Strong fairness (`SF_vars`) only on `\E ex \in BOOLEAN : ShellFinishExec(s, ex)`. In real Rust (`src/shell/mod.rs`), `shell_event_tx` is an unbounded channel, so finishing a command is never blocked by queue capacity; in the finite model (`MaxQueueLen = 2`), finishing while `shell_pt_active[s] = TRUE` enqueues two events (`LeavePassthrough` + `Finished`), so spontaneous alt-screen toggling (`EnterPassthrough`/`LeavePassthrough`) repeatedly toggles `ShellFinishExec`'s enabling guard. `SF_vars` bridges only that finite-queue artifact.

## Step 1 — Check Whether Your Change Touches Verified Code

Run:

```bash
git diff 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37 -- src/app.rs src/session.rs src/shell/mod.rs lua/nvsh_bridge.lua
```

If output is empty and working tree has no edits in those four files, the model already matches the code at the sync commit; skip to Step 3 only if you want a baseline rerun.

If any covered function changed, update `specs/SessionProtocol.tla` first so every changed guard, state transition, or RPC message matches the real code 1-to-1. Keep every indivisible TLA+ action aligned to one indivisible step in code.

## Step 2 — Run the Checker

Run all four safety invariants and all three temporal liveness properties (auto-downloads and SHA256-verifies `tla2tools.jar` v1.8.0 into `.cache/` on first run):

```bash
./scripts/verify-session-protocol.sh
```

To recheck one safety invariant or only the liveness suite quickly while iterating:

```bash
./scripts/verify-session-protocol.sh --invariant PassthroughTargetsLiveRunningSession
./scripts/verify-session-protocol.sh --liveness
./scripts/verify-session-protocol.sh --liveness PassthroughEventuallyExits
```

Read every TLC result with the `/statechart` skill. When TLC reports a violation, `/statechart` renders the shortest counterexample path in plain words; when a check passes, `/statechart` draws the state-transition chart.

## Step 3 — Triage Failures (Real Bug vs Modeling Error)

For every violated invariant or temporal property, walk the TLC counterexample state by state and check each transition against the line in `src/app.rs`, `src/shell/mod.rs`, or `lua/nvsh_bridge.lua` named in `specs/SessionProtocol.tla`:

1. **Real bug**: every step in the trace is possible in the real code. Report the finding with the shortest path in the code's terms (`AppRuntime`, `NvimIncoming`, `ShellEvent`, etc.). Never weaken the invariant or hide the race in the model to force a pass.
2. **Modeling error**: a step in the trace does something the real code forbids (for example, invoking a transition on a dead channel or ignoring a guard that actually exists in Rust/Lua). Tighten the TLA+ action to match the code and rerun Step 2.

### Known Baseline at Sync Commit `0fe2015`

- Safety (`Sessions = {1, 2}, MaxCmdId = 2, MaxQueueLen = 2`, 682,979 states generated, 152,837 distinct states):
  - `PassthroughTargetsLiveRunningSession`: **PASS**
  - `EscapeStateCleanInNvimMode`: **PASS**
  - `PassthroughMatchesActiveFocus`: **PASS**
  - `ActiveSessionExists`: **PASS**
- Liveness (`Sessions = {1, 2}, MaxCmdId = 1, MaxQueueLen = 2`, `LivenessSpec`, 180,883 states generated, 40,907 distinct states):
  - `SubmittedCommandEventuallySettles`: **PASS**
  - `PassthroughEventuallyExits`: **PASS**
  - `ShellToAppEventuallyDrains`: **PASS**

Any failing check indicates a regression introduced by the change under review (or a model/code mismatch to triage above).

## Step 4 — Advance the Sync Commit

Move the sync commit forward in BOTH this file (`Coverage Record`) and the header comment of `specs/SessionProtocol.tla` **only after**:

1. Every edited function in the covered files is confirmed to match `specs/SessionProtocol.tla` line-for-line.
2. `./scripts/verify-session-protocol.sh` has been executed on the final diff and every finding or pass matches expectation.

## Scope and Bounds

- **Safety bounds**: `Sessions = {1, 2}`, `MaxCmdId = 2`, `MaxQueueLen = 2` per FIFO channel (`nvim_to_app`, `shell_to_app`, `app_to_nvim`, `shell_queue`).
- **Liveness bounds**: `Sessions = {1, 2}`, `MaxCmdId = 1`, `MaxQueueLen = 2`. Under `MaxCmdId = 2, MaxQueueLen = 2`, `app_to_nvim` can fill with two `Finished` replies while an adversarial infinite `NvimRequestPassthrough`/`NvimSwitchFocus` loop keeps `Len(nvim_to_app) >= 1`, starving `NvimHandleFinishCommand` (which requires 2 free `nvim_to_app` slots on `exited = TRUE`) — an artifact of the 2-slot model queue, whereas real Neovim RPC channels are unbounded. Likewise, `nvim_to_app` itself does not unconditionally drain because a user may infinitely switch focus.
- **Not covered**: Persistent PTY session leader (`src/shell/pty_leader.rs`: `SCM_RIGHTS` socketpair, `SIGCHLD` self-pipe, `ActiveChild` reaping, `tcsetpgrp` handoff), Prompt LSP async request/response & formatting (`src/shell/lsp.rs`, `nvsh_lsp` in `lua/nvsh_bridge.lua`), PTY byte rendering (`src/render/mod.rs`), `OutputLines` streaming, isolated `cmd &` background pipes, `HistoryStore` persistence, `GridState` compositing, and `Ctrl+C` OS signal delivery.
