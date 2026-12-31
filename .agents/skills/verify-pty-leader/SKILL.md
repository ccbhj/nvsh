---
name: verify-pty-leader
description: Verify nvsh's persistent PTY session leader protocol with TLA+/TLC. Use when changing PtySessionLeader, session_leader_main, handle_spawn_request, reap_children, or wait_done_status (src/shell/pty_leader.rs), NvshProcessLauncher::spawn or KillPgidOnDrop (src/shell/mod.rs), or PtyControl::send_sigint (src/shell/pty.rs).
---

# Verify PTY Leader Protocol

Exhaustively checks every concurrent interleaving of parent spawn RPCs, grandchild process-group/foreground handoff, `SIGCHLD` reaping, `done_pipe` status delivery, `KillPgidOnDrop` cancellation, and session-leader teardown against `specs/PtyLeaderProtocol.tla` using TLC (`tla2tools.jar` v1.8.0).

## Coverage Record

- **Sync commit**: `0fe201549bfd11fe67a3f074fa7f70ca12ef5a37`
- **Covered files and functions**:
  - `src/shell/pty_leader.rs`: `PtySessionLeader::spawn_child`, `Drop for PtySessionLeader`, `wait_done_status`, `leader_sigchld_handler`, `ActiveChild`, `session_leader_main`, `reap_children`, `handle_spawn_request`
  - `src/shell/mod.rs`: `NvshProcessLauncher::spawn`, `KillPgidOnDrop`, `Drop for KillPgidOnDrop`
  - `src/shell/pty.rs`: `PtyControl::send_sigint` (consumer of `TIOCGPGRP` foreground PGID)

## Properties Checked

- **`ForegroundPgidAlwaysLive`**: Whenever the session leader is alive and the PTY foreground process group (`pty_fg_pgid`) is not `leader_pgid`, at least one live (unreaped) child process exists in that process group. *Harm if broken*: `PtyControl::send_sigint` (`TIOCGPGRP`) targets a dead PGID (`ESRCH`), Ctrl-C stops reaching live children, and live `/dev/tty` readers receive `SIGTTIN`.
- **`EverySpawnedChildTrackedUntilReaped`**: Whenever the session leader is alive, replied `errno = 0` for a spawned child, and that child has not yet been reaped, it is tracked in `children` with an open `done_fd`. *Harm if broken*: parent `wait_done_status(done_rx)` receives unexpected EOF while the child is still running and the leader loses control over its exit status, foreground restoration, and teardown `SIGHUP`.
- **`NoDoneFdLeakAfterTeardown`**: Once the session leader has exited and all spawn RPCs have settled, zero `done_fd` write ends remain open in the leader and every spawned child has either exited/reaped or received `SIGHUP`/`SIGKILL`. *Harm if broken*: closing a session leaves orphaned background processes alive or hangs `wait_done_status` on leaked pipe write ends.
- **`ReapedChildDeliversStatus`**: Whenever a child is reaped normally while the session leader is alive, the parent's `done_rx` receives a real 4-byte `waitpid` status rather than premature EOF. *Harm if broken*: completed commands fail with `UnexpectedEof` (and `KillPgidOnDrop` fires `SIGKILL` on the unwound error path) instead of returning their real exit code.
- **`NoLeaderDoneFdLeak`**: The session leader never holds an open `done_fd` outside its `children` table, and holds zero open `done_fd`s after teardown. *Harm if broken*: leaked pipe write ends exhaust the long-lived leader's file descriptors and deadlock parent `wait_done_status` reads.
- **`ExecFailureNeverTrackedOrZombie`**: Whenever `execve` (or pre-exec setup) fails with `errno != 0`, the failed grandchild is reaped synchronously, its `done_fd` is closed, and it never enters `children`. *Harm if broken*: typos or non-executable commands leak zombie grandchildren and corrupt `children` table slots.
- **`NoSpuriousKillAfterNormalExit`**: Once `wait_done_status(done_rx)` returns a 4-byte exit status, `KillPgidOnDrop` is disarmed and never sends `SIGKILL` to `-pgid`. *Harm if broken*: dropping a completed `ChildProcess` future kills live pipeline siblings or a reused PGID.

## Step 1 — Check Whether Your Change Touches Verified Code

Run:

```bash
git diff 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37 -- src/shell/pty_leader.rs src/shell/mod.rs src/shell/pty.rs
```

If output is empty and the working tree has no edits in those three files, the model already matches the code at the sync commit; skip to Step 2 only if you want a baseline rerun.

If any covered function changed, update `specs/PtyLeaderProtocol.tla` first so every changed guard, state transition, signal target, or `tcsetpgrp`/`done_fd` path matches the real code 1-to-1. Keep every indivisible TLA+ action aligned to one indivisible step in the Rust code.

## Step 2 — Run the Checker

Run all seven invariants independently (uses `.cache/tla2tools-1.8.0.jar`, downloading and SHA256-verifying on first run):

```bash
./scripts/verify-pty-leader.sh
```

To recheck a single invariant while iterating:

```bash
./scripts/verify-pty-leader.sh --invariant ForegroundPgidAlwaysLive
```

To run all invariants together in one TLC invocation:

```bash
./scripts/verify-pty-leader.sh --combined
```

Read every TLC result with the `/statechart` skill. When TLC reports a violation, `/statechart` renders the shortest counterexample path in plain words; when a check passes, `/statechart` draws the state-transition chart.

## Step 3 — Triage Failures (Real Bug vs Modeling Error)

For every violated invariant, walk the TLC counterexample state by state and compare each transition against the line in `src/shell/pty_leader.rs` or `src/shell/mod.rs` cited in `specs/PtyLeaderProtocol.tla`:

1. **Real bug**: every step in the trace is possible in the real code. Report the finding with the shortest counterexample in the code's terms (`handle_spawn_request`, `reap_children`, `ActiveChild`, `done_fd`, `tcsetpgrp`, `KillPgidOnDrop`). Never weaken an invariant or hide a real branch in the model to force a pass.
2. **Modeling error**: a step in the trace violates a real Rust or POSIX guard (for example, `Drop for PtySessionLeader` firing while `Mutex<PtySessionLeader>` is locked, or `tcsetpgrp` succeeding on a non-existent PGID). Tighten the TLA+ action to match the code and rerun Step 2.

### Known Baseline at Sync Commit `0fe2015`

All seven invariants **PASS** (707,355 states generated, 212,921 distinct states, depth 21):

- `ForegroundPgidAlwaysLive`: **PASS**
- `EverySpawnedChildTrackedUntilReaped`: **PASS**
- `NoDoneFdLeakAfterTeardown`: **PASS**
- `ReapedChildDeliversStatus`: **PASS**
- `NoLeaderDoneFdLeak`: **PASS**
- `ExecFailureNeverTrackedOrZombie`: **PASS**
- `NoSpuriousKillAfterNormalExit`: **PASS**

Any failure in these seven invariants indicates a regression introduced by the change under review (or a model/code mismatch to triage above).

## Step 4 — Advance the Sync Commit

Move the sync commit forward in BOTH this file (`Coverage Record`) and the header comment of `specs/PtyLeaderProtocol.tla` **only after**:

1. Every edited function in `src/shell/pty_leader.rs`, `src/shell/mod.rs`, and `src/shell/pty.rs` is confirmed to match `specs/PtyLeaderProtocol.tla` 1-to-1.
2. `./scripts/verify-pty-leader.sh` has been run on the final diff and every PASS/FAIL outcome matches the documented baseline (or newly fixed properties now PASS).

## Scope and Bounds

- **Bounds**: `MaxChildren = 3`, `MaxTableCap = 2` (bounds `MAX_ACTIVE_CHILDREN = 128` so table-full branches are exhaustively reached), `PgModes = {"NewFg", "NewBg", "JoinFg", "InheritFg"}` (note: `PtyLeaderProtocol.tla` also defines `JoinBg` and `InheritBg` if you want to extend `PgModes` in a targeted run).
- **Not covered**: `WUNTRACED` stop/resume (`SIGTSTP`/`SIGCONT`) transitions, `REQ_SET_FG` (`PtySessionLeader::set_foreground`), teardown `SIGHUP`+`SIGCONT` wakeup for stopped jobs, `PtySessionLeader::spawn` bootstrap failure paths (`setsid`/`TIOCSCTTY` failure before the 1-byte ready ack), `SCM_RIGHTS` malformed-message parsing and `REQ_BUF_CAP`/`MAX_FDS`/`MAX_ARGS_OR_ENV` bounds, grandchild `dup2`/`/dev/null` fd staging, `Drop for PtySessionLeader`'s 250ms `waitpid` timeout fallback (`kill(-leader_pid, SIGHUP)` + `SIGKILL`), multi-session coordination (`specs/SessionProtocol.tla`), PTY byte rendering, and liveness/fairness properties.
