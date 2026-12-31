mod common;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};

use common::DomainHarness;
use nvsh::app::{AppMode, RenderAction};
use nvsh::nvim::NvimIncoming;
use nvsh::types::SessionLifecycle;

#[tokio::test]
async fn running_state_allows_normal_browsing_and_i_enters_passthrough_for_canonical_stdin() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Start a canonical line-buffered interactive command (`head -n 1` keeps ICANON on, no AltScreen).
    h.input("val=$(head -n 1) && echo \"READ_OK:$val\"<CR>")
        .await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("session entered Running State");
    h.pump_for(Duration::from_millis(80)).await;

    // Must still be in Nvim Normal Mode (not auto-switched to Passthrough).
    assert_eq!(h.rt.mode, AppMode::Nvim);

    // Pressing `i` in Running State must trigger ADR-0003 Passthrough Mode!
    h.send_key(KeyCode::Char('i'), KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("pressing 'i' in Running State entered Passthrough Mode");

    // Feed canonical stdin through production `AppRuntime::handle_key`.
    h.send_text_keys("nvsh_stdin_value\r").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("canonical stdin command finished cleanly");
    h.pump_for(Duration::from_millis(80)).await;

    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l.contains("READ_OK:nvsh_stdin_value")),
        "expected canonical stdin output in Session Buffer: {lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn alt_screen_auto_passthrough_escape_chord_snapshot_and_i_resume() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Enter AltScreen, draw text, wait on `read` so Passthrough stays open until we resume & send Enter.
    h.input("printf '\\033[?1049h\\033[1;1HTUI_CAPTURED_LINE'; read _done; printf '\\033[?1049l'<CR>")
        .await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("DECSET 1049 auto-entered Passthrough Mode");
    h.pump_for(Duration::from_millis(80)).await;

    // Send Escape Chord <C-\><C-n> through production AppRuntime::handle_key.
    h.send_key(KeyCode::Char('\\'), KeyModifiers::CONTROL).await;
    h.send_key(KeyCode::Char('n'), KeyModifiers::CONTROL).await;
    assert_eq!(h.rt.mode, AppMode::Nvim, "Escape Chord must return to Nvim Normal Mode");
    h.pump_for(Duration::from_millis(80)).await;

    // Verify PTY screen snapshot was captured into the Session Buffer while process is still Running.
    assert_eq!(
        h.rt.sessions.get(sid).unwrap().lifecycle,
        SessionLifecycle::Running
    );
    let snap_lines = h.buf_lines(sid).await;
    assert!(
        snap_lines.iter().any(|l| l.contains("TUI_CAPTURED_LINE")),
        "expected PTY snapshot in Session Buffer: {snap_lines:?}"
    );

    // Press `i` in Normal Mode while still Running -> resumes Passthrough Mode (ADR-0003).
    h.send_key(KeyCode::Char('i'), KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("pressing 'i' resumed Passthrough Mode");

    // Send Enter to unblock `read _done` and finish cleanly back in Idle + Nvim mode.
    h.send_key(KeyCode::Enter, KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("resumed TUI command exited cleanly");

    h.shutdown().await;
}

#[tokio::test]
async fn ctrl_c_interrupts_running_foreground_process_without_quitting_nvsh() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.input("sleep 10<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 10 running");
    h.pump_for(Duration::from_millis(80)).await;

    // Ctrl-C in Nvim mode while Running sends SIGINT to the foreground process group.
    h.send_key(KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("sleep 10 interrupted by Ctrl+C");

    assert!(!h.rt.should_quit, "Ctrl+C must never quit nvsh");
    let exit_code = h
        .eval_lua(
            "local e = _G.nvsh.get_executions(vim.api.nvim_get_current_buf()); return e[#e].exit_code",
        )
        .await
        .as_i64()
        .unwrap();
    assert_ne!(exit_code, 0, "interrupted process should have non-zero exit code");

    h.shutdown().await;
}

#[tokio::test]
async fn background_job_streams_to_isolated_output_block_without_disrupting_prompt() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Launch a background job that sleeps briefly before printing.
    h.run_command("sleep 0.15 && echo bg_isolated_done &").await;

    // Session is already back in Idle State; immediately run a foreground command on the Active Prompt.
    assert_eq!(
        h.rt.sessions.get(sid).unwrap().lifecycle,
        SessionLifecycle::Idle
    );
    h.run_command("echo fg_clean_output").await;

    // Wait for the background job output to arrive in its own isolated Output Block.
    h.pump_for(Duration::from_millis(350)).await;

    let lines = h.buf_lines(sid).await;
    let bg_pos = lines
        .iter()
        .position(|l| l == "bg_isolated_done")
        .unwrap_or_else(|| panic!("missing bg_isolated_done in {lines:?}"));
    let fg_cmd_pos = lines
        .iter()
        .position(|l| l == "$ echo fg_clean_output")
        .unwrap_or_else(|| panic!("missing fg command in {lines:?}"));
    let fg_out_pos = lines
        .iter()
        .position(|l| l == "fg_clean_output")
        .unwrap_or_else(|| panic!("missing fg output in {lines:?}"));

    assert!(
        bg_pos < fg_cmd_pos,
        "background job output must stay isolated in its own Output Block above subsequent commands: {lines:?}"
    );
    assert!(fg_out_pos > fg_cmd_pos);
    assert_eq!(lines.last().map(|s| s.as_str()), Some(""));

    h.shutdown().await;
}

#[tokio::test]
async fn active_session_change_exits_passthrough_and_stale_request_is_ignored() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.input("sleep 10<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 10 running");
    h.pump_for(Duration::from_millis(80)).await;

    // Enter Passthrough on the active running session.
    h.send_key(KeyCode::Char('i'), KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("entered Passthrough Mode");

    // Repro TLC Finding #1a: queued focus switch away from sid must exit Passthrough.
    let leave_action = h
        .rt
        .handle_nvim_batch(vec![NvimIncoming::ActiveSessionChanged {
            session_id: None,
        }])
        .await;
    assert_eq!(leave_action, RenderAction::NvimFull);
    assert_eq!(h.rt.active_session_id, None);
    assert_eq!(
        h.rt.mode,
        AppMode::Nvim,
        "focus switch away from passthrough session must return to Nvim mode"
    );

    // Repro TLC Finding #1b: stale RequestPassthrough for unfocused session must not hijack mode.
    let stale_action = h
        .rt
        .handle_nvim_batch(vec![NvimIncoming::RequestPassthrough { session_id: sid }])
        .await;
    assert_eq!(stale_action, RenderAction::None);
    assert_eq!(
        h.rt.mode,
        AppMode::Nvim,
        "stale RequestPassthrough for unfocused session must be ignored"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn stale_active_session_change_after_shell_exit_does_not_resurrect_ghost_focus() {
    let mut h = DomainHarness::start().await;
    let sid1 = h.current_buf().await;

    // Open a second session so exiting it leaves the workspace alive.
    h.input("<Esc>:NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.active_session_id.is_some_and(|id| id != sid1)
    })
    .await
    .expect("second session created and focused");
    let sid2 = h.rt.active_session_id.unwrap();
    h.pump_for(Duration::from_millis(80)).await;

    // Exit the shell in session 2 so AppRuntime destroys it via ShellEvent::Finished(exited_shell=true).
    h.input("exit 0<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| rt.sessions.get(sid2).is_none())
        .await
        .expect("session 2 destroyed after shell exit");

    // Repro TLC Finding #2: a stale queued ActiveSessionChanged(Some(sid2)) must not point focus at a destroyed session.
    h.rt.handle_nvim_batch(vec![NvimIncoming::ActiveSessionChanged {
        session_id: Some(sid2),
    }])
    .await;
    assert_eq!(
        h.rt.active_session_id, None,
        "stale ActiveSessionChanged for destroyed session must not set ghost active_session_id"
    );
    assert!(
        h.rt.active_session_id
            .is_none_or(|id| h.rt.sessions.get(id).is_some()),
        "active_session_id must always reference a live session when Some"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn dev_tty_apps_and_fzf_run_in_passthrough_without_sigttin_stop() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // 1. Any external command accessing `/dev/tty` must bind to nvsh's internal PTY (no SIGTTIN/SIGTTOU).
    h.run_command("sh -c 'test -r /dev/tty && test -w /dev/tty && echo DEV_TTY_OK'")
        .await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "DEV_TTY_OK"),
        "external process must have a readable/writable /dev/tty: {lines:?}"
    );

    // 2. Real `fzf` test (standalone + piped command substitution) when `fzf` is installed.
    let has_fzf = std::process::Command::new("sh")
        .args(["-c", "command -v fzf >/dev/null 2>&1"])
        .status()
        .is_ok_and(|s| s.success());
    if has_fzf {
        // Standalone `fzf` must enter Passthrough Mode (never `[1]+Stopped fzf`) and exit on Esc.
        h.input("fzf<CR>").await;
        h.pump_until(Duration::from_secs(4), |rt| {
            rt.mode == AppMode::Passthrough(sid)
        })
        .await
        .expect("standalone fzf must enter Passthrough Mode without stopping");
        h.pump_for(Duration::from_millis(80)).await;
        h.send_key(KeyCode::Esc, KeyModifiers::NONE).await;
        h.pump_until(Duration::from_secs(4), |rt| {
            rt.sessions
                .get(sid)
                .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
                && rt.mode == AppMode::Nvim
        })
        .await
        .expect("fzf exited cleanly on Esc");
        h.pump_for(Duration::from_millis(80)).await;
        let after_esc = h.buf_lines(sid).await;
        assert!(
            !after_esc.iter().any(|l| l.contains("Stopped")),
            "fzf must never be stopped by SIGTTIN/SIGTTOU: {after_esc:?}"
        );

        // Piped command substitution: `val=$(printf 'apple\nbanana\n' | fzf) && echo "PICKED:$val"`.
        h.input("val=$(printf 'apple\\nbanana\\n' | fzf) && echo \"PICKED:$val\"<CR>")
            .await;
        h.pump_until(Duration::from_secs(4), |rt| {
            rt.mode == AppMode::Passthrough(sid)
        })
        .await
        .expect("piped fzf entered Passthrough Mode");
        h.pump_for(Duration::from_millis(120)).await;
        h.send_key(KeyCode::Enter, KeyModifiers::NONE).await;
        h.pump_until(Duration::from_secs(4), |rt| {
            rt.sessions
                .get(sid)
                .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
                && rt.mode == AppMode::Nvim
        })
        .await
        .expect("piped fzf selection finished");
        h.pump_for(Duration::from_millis(80)).await;

        let picked_lines = h.buf_lines(sid).await;
        assert!(
            picked_lines
                .iter()
                .any(|l| l == "PICKED:apple" || l == "PICKED:banana"),
            "expected clean PICKED:<item> without TUI artifacts after piped fzf: {picked_lines:?}"
        );
    }

    h.shutdown().await;
}

#[tokio::test]
async fn ctrl_c_interrupts_high_throughput_yes_promptly_without_backlog_freeze() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.input("yes<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("yes entered Running State");

    // Let `yes` stream continuously at full throughput for 1.5s.
    h.pump_for(Duration::from_millis(1500)).await;

    let interrupt_started = std::time::Instant::now();
    h.send_key(KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_millis(1500), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("Ctrl-C must return high-throughput `yes` to Idle within 1.5s");

    // Verify Neovim itself has actually processed `finish_command` and is responsive
    // (not still frozen behind a backlog of queued `append_output` RPC frames).
    let exit_code = tokio::time::timeout(
        Duration::from_millis(1500),
        h.eval_lua(
            "local e = _G.nvsh.get_executions(vim.api.nvim_get_current_buf()); return e[#e].exit_code",
        ),
    )
    .await
    .expect("Neovim stayed frozen >1.5s after Ctrl-C (RPC backlog not drained)")
    .as_i64()
    .expect("expected non-nil exit_code after finish_command");
    let elapsed = interrupt_started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "Ctrl-C to responsive Neovim Active Prompt took {elapsed:?} (must be <1.5s)"
    );
    assert!(!h.rt.should_quit, "Ctrl-C must never quit nvsh");
    assert_ne!(exit_code, 0, "interrupted `yes` should have non-zero exit code");

    let lines_after_yes = h.buf_lines(sid).await;
    assert!(
        lines_after_yes.iter().any(|l| l == "y"),
        "expected `yes` to stream output lines before Ctrl-C"
    );
    assert_eq!(
        lines_after_yes.last().map(String::as_str),
        Some(""),
        "expected a fresh Active Prompt after Ctrl-C"
    );

    // Follow-up command must execute cleanly with zero leaked `y` lines from the interrupted PTY.
    h.run_command("echo AFTER_YES_OK").await;
    let lines_after_followup = h.buf_lines(sid).await;
    let followup_cmd_idx = lines_after_followup
        .iter()
        .rposition(|l| l == "$ echo AFTER_YES_OK")
        .expect("missing follow-up command header");
    let followup_tail = &lines_after_followup[followup_cmd_idx + 1..];
    assert_eq!(
        followup_tail,
        &["AFTER_YES_OK".to_string(), String::new()],
        "follow-up command output must be clean with no leftover `y` lines"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn bounded_high_volume_command_delivers_all_lines_without_loss() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("seq 1 1000").await;
    let lines = h.buf_lines(sid).await;
    let cmd_idx = lines
        .iter()
        .position(|l| l == "$ seq 1 1000")
        .expect("missing `$ seq 1 1000` header");
    assert_eq!(
        lines.last().map(String::as_str),
        Some(""),
        "expected trailing empty Active Prompt"
    );
    let output_lines = &lines[cmd_idx + 1..lines.len() - 1];
    assert_eq!(
        output_lines.len(),
        1000,
        "expected all 1000 lines from `seq 1 1000`, got {}",
        output_lines.len()
    );
    assert_eq!(output_lines[0], "1");
    assert_eq!(output_lines[499], "500");
    assert_eq!(output_lines[999], "1000");

    h.shutdown().await;
}

static JOB_CTRL_TEST_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

async fn wait_insert_mode(h: &mut DomainHarness) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if h.eval_lua("return vim.fn.mode()").await.as_str() == Some("i") {
            return;
        }
        h.pump_for(Duration::from_millis(20)).await;
    }
    panic!("expected Neovim to enter Insert mode at Active Prompt");
}

#[tokio::test]
async fn ctrl_z_suspends_running_command_and_jobs_bg_fg_manage_lifecycle() {
    let _gate = JOB_CTRL_TEST_GATE.acquire().await.unwrap();
    let tmp = std::env::temp_dir().join(format!(
        "nvsh_job_ctrl_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let go_bg = tmp.join("go_bg");
    let go_fg = tmp.join("go_fg");

    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    wait_insert_mode(&mut h).await;

    // 1. Run `sh -c '...'`, wait for BEFORE_STOP, then press Ctrl-Z in Nvim mode.
    let cmd = format!(
        "sh -c 'echo BEFORE_STOP; while [ ! -f \"{}\" ]; do sleep 0.03; done; echo BG_ISOLATED_OUT; while [ ! -f \"{}\" ]; do sleep 0.03; done; echo FG_RESUMED_DONE'",
        go_bg.display(),
        go_fg.display()
    );
    h.input(&format!("{cmd}<CR>")).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sh command entered Running State");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if h.buf_lines(sid).await.iter().any(|l| l == "BEFORE_STOP") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for BEFORE_STOP"
        );
        h.pump_for(Duration::from_millis(30)).await;
    }

    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("Ctrl-Z suspended command and returned to Idle prompt");
    h.pump_for(Duration::from_millis(80)).await;

    let lines_after_stop = h.buf_lines(sid).await;
    assert!(
        lines_after_stop
            .iter()
            .any(|l| l.contains("[1]+  Stopped") && l.contains("sh -c")),
        "expected `[1]+  Stopped` in buffer: {lines_after_stop:?}"
    );
    let first_status = h
        .eval_lua(
            "local e = _G.nvsh.get_executions(vim.api.nvim_get_current_buf()); return e[1].status",
        )
        .await;
    assert_eq!(
        first_status.as_str(),
        Some("backgrounded"),
        "Ctrl-Z suspended Execution must keep metadata status == 'backgrounded'"
    );

    // 2. `jobs` reports the suspended job; `bg %1` resumes it in background while Idle.
    h.run_command("jobs").await;
    let lines_after_jobs = h.buf_lines(sid).await;
    assert!(
        lines_after_jobs
            .iter()
            .any(|l| l.contains("[1]+  Stopped") && l.contains("sh -c")),
        "expected job in `jobs` output: {lines_after_jobs:?}"
    );

    h.run_command("bg %1").await;
    assert_eq!(
        h.rt.sessions.get(sid).unwrap().lifecycle,
        SessionLifecycle::Idle
    );

    // Signal the bg-resumed job to emit output while Session Buffer is Idle.
    std::fs::write(&go_bg, "1").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut lines_with_bg = Vec::new();
    while tokio::time::Instant::now() < deadline {
        h.pump_for(Duration::from_millis(40)).await;
        lines_with_bg = h.buf_lines(sid).await;
        if lines_with_bg.iter().any(|l| l == "BG_ISOLATED_OUT") {
            break;
        }
    }
    let bg_out_pos = lines_with_bg
        .iter()
        .position(|l| l == "BG_ISOLATED_OUT")
        .unwrap_or_else(|| panic!("missing BG_ISOLATED_OUT in {lines_with_bg:?}"));
    let jobs_cmd_pos = lines_with_bg
        .iter()
        .position(|l| l == "$ jobs")
        .expect("missing `$ jobs` header");
    assert!(
        bg_out_pos < jobs_cmd_pos,
        "bg output must isolate into the original Execution block before `$ jobs`: {lines_with_bg:?}"
    );
    assert_eq!(lines_with_bg.last().map(String::as_str), Some(""));

    // 3. `fg %1` resumes to completion.
    wait_insert_mode(&mut h).await;
    h.input("fg %1<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("fg %1 entered Running State");
    std::fs::write(&go_fg, "1").unwrap();
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("fg %1 completed cleanly");
    h.pump_for(Duration::from_millis(80)).await;
    let lines_after_fg = h.buf_lines(sid).await;
    assert!(
        lines_after_fg.iter().any(|l| l == "FG_RESUMED_DONE"),
        "expected FG_RESUMED_DONE in buffer: {lines_after_fg:?}"
    );

    // 4. Repeated Ctrl-Z cycle: `sleep 30` -> Ctrl-Z -> `fg` -> second Ctrl-Z -> `kill %1`.
    wait_insert_mode(&mut h).await;
    h.input("sleep 30<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 30 running");
    h.pump_for(Duration::from_millis(80)).await;
    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("first Ctrl-Z on sleep 30");
    wait_insert_mode(&mut h).await;

    h.input("fg<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("fg resumed sleep 30");
    h.pump_for(Duration::from_millis(80)).await;
    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("second Ctrl-Z on fg sleep 30");
    wait_insert_mode(&mut h).await;

    h.run_command("kill %1").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.run_command("jobs").await;
    let after_kill_lines = h.buf_lines(sid).await;
    assert!(
        after_kill_lines
            .iter()
            .any(|l| l.contains("Terminated") && l.contains("sleep 30")),
        "expected Terminated sleep 30 from jobs after kill %1: {after_kill_lines:?}"
    );

    // Second `jobs` reports nothing left.
    h.run_command("jobs").await;
    let final_lines = h.buf_lines(sid).await;
    let last_jobs_idx = final_lines
        .iter()
        .rposition(|l| l == "$ jobs")
        .expect("missing final `$ jobs`");
    assert!(
        final_lines[last_jobs_idx + 1..]
            .iter()
            .all(|l| l.is_empty()),
        "expected empty jobs list after reporting Terminated: {final_lines:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    h.shutdown().await;
}

#[tokio::test]
async fn background_amp_job_appears_in_jobs_and_can_be_foregrounded() {
    let _gate = JOB_CTRL_TEST_GATE.acquire().await.unwrap();
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("sleep 30 &").await;
    assert_eq!(
        h.rt.sessions.get(sid).unwrap().lifecycle,
        SessionLifecycle::Idle
    );
    let after_amp = h.buf_lines(sid).await;
    assert!(
        after_amp.iter().any(|l| l.starts_with("[1] ")),
        "expected `[1] <pid>` line for `sleep 30 &`: {after_amp:?}"
    );

    h.run_command("jobs").await;
    let after_jobs = h.buf_lines(sid).await;
    assert!(
        after_jobs
            .iter()
            .any(|l| l.contains("[1]+  Running") && l.contains("sleep 30")),
        "expected `[1]+  Running  sleep 30` in `jobs`: {after_jobs:?}"
    );

    wait_insert_mode(&mut h).await;
    h.input("fg %1<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("fg %1 moved background sleep 30 to foreground");
    h.pump_for(Duration::from_millis(80)).await;

    h.send_key(KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("Ctrl-C interrupted foregrounded `&` job cleanly");
    h.pump_for(Duration::from_millis(60)).await;

    let exit_code = h
        .eval_lua(
            "local e = _G.nvsh.get_executions(vim.api.nvim_get_current_buf()); return e[#e].exit_code",
        )
        .await
        .as_i64()
        .unwrap();
    assert_ne!(exit_code, 0, "Ctrl-C on fg %1 should yield non-zero exit code");

    h.run_command("jobs").await;
    let final_lines = h.buf_lines(sid).await;
    let last_jobs_idx = final_lines
        .iter()
        .rposition(|l| l == "$ jobs")
        .expect("missing `$ jobs`");
    assert!(
        final_lines[last_jobs_idx + 1..]
            .iter()
            .all(|l| l.is_empty()),
        "jobs should be empty after foregrounded job was interrupted: {final_lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn passthrough_tui_ctrl_z_exits_passthrough_and_fg_resumes() {
    let _gate = JOB_CTRL_TEST_GATE.acquire().await.unwrap();
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    wait_insert_mode(&mut h).await;

    // Enter alt-screen and raw non-canonical mode (ISIG on so 0x1a raises kernel SIGTSTP).
    h.input(
        "sh -c 'printf \"\\033[?1049h\\033[1;1HTUI_RAW_READY\"; stty -icanon -echo isig; read _done; stty icanon echo; printf \"\\033[?1049l\"; sleep 0.05; printf \"AFTER_TUI_FG\\n\"'<CR>",
    )
    .await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("alt-screen/raw process auto-entered Passthrough Mode");
    h.pump_for(Duration::from_millis(120)).await;

    // Ctrl-Z in Passthrough sends 0x1a -> kernel SIGTSTP -> exits Passthrough back to Nvim Idle prompt.
    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("0x1a stopped Passthrough TUI and returned to Nvim Idle prompt");
    h.pump_for(Duration::from_millis(80)).await;

    let stopped_lines = h.buf_lines(sid).await;
    assert!(
        stopped_lines.iter().any(|l| l.contains("[1]+  Stopped")),
        "expected Stopped job notice after Passthrough Ctrl-Z: {stopped_lines:?}"
    );

    // Running `jobs` stays in Nvim mode (alt-screen was cleared cleanly on suspend).
    h.run_command("jobs").await;
    assert_eq!(h.rt.mode, AppMode::Nvim);
    let jobs_lines = h.buf_lines(sid).await;
    assert!(
        jobs_lines.iter().any(|l| l.contains("[1]+  Stopped")),
        "expected suspended TUI in `jobs`: {jobs_lines:?}"
    );

    // `fg` restores saved termios & alt-screen -> re-enters Passthrough cleanly.
    h.input("fg<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("fg resumed TUI back into Passthrough Mode");
    h.pump_for(Duration::from_millis(100)).await;
    assert_eq!(h.rt.mode, AppMode::Passthrough(sid));

    // Feed Enter in Passthrough to unblock `read _done` and exit cleanly.
    h.send_key(KeyCode::Enter, KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("resumed TUI completed and exited Passthrough cleanly");
    h.pump_for(Duration::from_millis(80)).await;

    let final_lines = h.buf_lines(sid).await;
    assert!(
        final_lines.iter().any(|l| l == "AFTER_TUI_FG"),
        "expected AFTER_TUI_FG output after fg resumed TUI: {final_lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn bare_percent_job_spec_shortcuts_bg_and_fg() {
    let _gate = JOB_CTRL_TEST_GATE.acquire().await.unwrap();
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    wait_insert_mode(&mut h).await;

    h.input("sleep 30<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 30 entered Running State");
    h.pump_for(Duration::from_millis(80)).await;

    // Suspend via Ctrl-Z.
    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("Ctrl-Z suspended sleep 30 back to Idle");
    h.pump_for(Duration::from_millis(60)).await;

    let lines = h.buf_lines(sid).await;
    assert!(
        lines
            .iter()
            .any(|l| l.contains("[1]+  Stopped") && l.contains("sleep 30")),
        "expected Stopped job notice: {lines:?}"
    );

    // Resume in background using `% &`.
    h.run_command("% &").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l.contains("[1]+ sleep 30 &")),
        "expected `% &` bg notice: {lines:?}"
    );

    h.run_command("jobs -r").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines
            .iter()
            .any(|l| l.contains("[1]+  Running") && l.contains("sleep 30")),
        "expected job running in `jobs -r`: {lines:?}"
    );

    // Bring to foreground using `%`, then interrupt with Ctrl-C.
    h.input("%<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("`%` foregrounded job into Running State");
    h.pump_for(Duration::from_millis(80)).await;

    h.send_key(KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("Ctrl-C interrupted foregrounded `%` job cleanly");
    h.pump_for(Duration::from_millis(60)).await;

    let exit_code = h
        .eval_lua(
            "local e = _G.nvsh.get_executions(vim.api.nvim_get_current_buf()); return e[#e].exit_code",
        )
        .await
        .as_i64()
        .unwrap();
    assert_ne!(exit_code, 0, "Ctrl-C on `%` should yield non-zero exit code");

    h.run_command("jobs").await;
    let final_lines = h.buf_lines(sid).await;
    let last_jobs_idx = final_lines
        .iter()
        .rposition(|l| l == "$ jobs")
        .expect("missing `$ jobs`");
    assert!(
        final_lines[last_jobs_idx + 1..]
            .iter()
            .all(|l| l.is_empty()),
        "jobs should be empty after foregrounded `%` job was interrupted: {final_lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn exit_warns_once_for_stopped_jobs_then_exits_cleanly() {
    let _gate = JOB_CTRL_TEST_GATE.acquire().await.unwrap();
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    wait_insert_mode(&mut h).await;

    h.input("sleep 30<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 30 started");
    h.pump_for(Duration::from_millis(80)).await;

    h.send_key(KeyCode::Char('z'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("sleep 30 stopped");
    h.pump_for(Duration::from_millis(60)).await;

    h.run_command("exit").await;
    assert!(!h.rt.should_quit, "first exit must stay alive with stopped job");
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l.contains("There are stopped jobs.")),
        "expected stopped-jobs warning: {lines:?}"
    );

    h.input("exit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| rt.should_quit)
        .await
        .expect("second exit should close session cleanly");

    h.shutdown().await;
}

#[tokio::test]
async fn manual_passthrough_on_tail_f_renders_live_pty_output_not_black_screen() {
    let tmp_path = std::env::temp_dir().join(format!(
        "nvsh_tail_passthrough_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&tmp_path, "LINE_ONE\nLINE_TWO\n").unwrap();

    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    h.input(&format!("tail -f \"{}\"<CR>", tmp_path.display()))
        .await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("tail -f started");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if h.buf_lines(sid).await.iter().any(|l| l == "LINE_TWO") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for LINE_TWO");
        h.pump_for(Duration::from_millis(30)).await;
    }

    // Pressing `a` in Normal mode while `tail -f` runs enters manual Passthrough.
    h.send_key(KeyCode::Char('a'), KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.mode == AppMode::Passthrough(sid)
    })
    .await
    .expect("pressing 'a' entered Passthrough Mode");

    // Verify the live PTY grid contains existing tail output (not a black screen).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = h.rt.latest_passthrough_frame(sid) {
            let lines = frame.to_lines();
            if lines.iter().any(|l| l.contains("LINE_ONE"))
                && lines.iter().any(|l| l.contains("LINE_TWO"))
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "manual Passthrough grid stayed blank instead of rendering tail -f output"
        );
        h.pump_for(Duration::from_millis(25)).await;
    }

    // Appending while in manual Passthrough streams live into the Passthrough frame.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp_path).unwrap();
        writeln!(f, "LINE_THREE").unwrap();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = h.rt.latest_passthrough_frame(sid)
            && frame.to_lines().iter().any(|l| l.contains("LINE_THREE"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "manual Passthrough grid did not update live with LINE_THREE"
        );
        h.pump_for(Duration::from_millis(25)).await;
    }

    // Escape chord returns to Nvim Normal mode; buffer has LINE_THREE without duplicate snapshot.
    h.send_key(KeyCode::Char('\\'), KeyModifiers::CONTROL).await;
    h.send_key(KeyCode::Char('n'), KeyModifiers::CONTROL).await;
    assert_eq!(h.rt.mode, AppMode::Nvim);
    h.pump_for(Duration::from_millis(80)).await;
    let buf_lines = h.buf_lines(sid).await;
    assert_eq!(
        buf_lines.iter().filter(|l| l.as_str() == "LINE_THREE").count(),
        1,
        "canonical Passthrough exit must not duplicate lines already in buffer: {buf_lines:?}"
    );

    // Ctrl-C interrupts `tail -f` cleanly back to Idle.
    h.send_key(KeyCode::Char('c'), KeyModifiers::CONTROL).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("Ctrl-C interrupted tail -f");

    let _ = std::fs::remove_file(&tmp_path);
    h.shutdown().await;
}
