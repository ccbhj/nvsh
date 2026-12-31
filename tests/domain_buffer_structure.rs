mod common;

use std::time::Duration;

use common::DomainHarness;

#[tokio::test]
async fn immutable_executions_reject_mutation_and_support_replay_and_edit_copy() {
    let mut h = DomainHarness::start().await;
    h.run_command("echo original_one").await;

    let before = h.current_lines().await;
    assert_eq!(before, vec!["$ echo original_one", "original_one", ""]);

    // Both Command Header (line 1) and Output Block (line 2) must be read-only (ADR-0002).
    h.input("<Esc>1Gdd2Gdd").await;
    h.pump_for(Duration::from_millis(80)).await;
    let after_dd = h.current_lines().await;
    assert_eq!(
        after_dd, before,
        "Command Header and Output Block must stay immutable"
    );

    // Normal <CR> on historical Command Header replays as a new Execution at bottom.
    h.input("1G<CR>").await;
    h.pump_for(Duration::from_millis(250)).await;
    let after_replay = h.current_lines().await;
    assert_eq!(
        after_replay,
        vec![
            "$ echo original_one",
            "original_one",
            "$ echo original_one",
            "original_one",
            ""
        ]
    );

    // Normal `e` on historical Execution copies command into Active Prompt in Insert Mode
    // without modifying the historical Command Header.
    h.input("<Esc>1Ge_edited<CR>").await;
    h.pump_for(Duration::from_millis(250)).await;
    let after_edit = h.current_lines().await;
    assert_eq!(
        after_edit[0], "$ echo original_one",
        "historical Command Header must stay intact"
    );
    assert_eq!(
        after_edit[after_edit.len() - 2],
        "original_one_edited",
        "copied & edited command should run as new Execution: {after_edit:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_scoped_undo_never_corrupts_past_executions() {
    let mut h = DomainHarness::start().await;
    h.run_command("echo first_exec").await;
    h.run_command("echo second_exec").await;

    let baseline = h.current_lines().await;
    assert_eq!(
        baseline,
        vec![
            "$ echo first_exec",
            "first_exec",
            "$ echo second_exec",
            "second_exec",
            ""
        ]
    );

    // Edit inside Active Prompt across multiple undo points, then mash `u` 10 times.
    h.input("draft_part1<Esc>a_part2<Esc>10u").await;
    h.pump_for(Duration::from_millis(100)).await;

    let after_undo = h.current_lines().await;
    assert_eq!(
        after_undo[..4],
        baseline[..4],
        "undo inside Active Prompt must NEVER alter past Executions: {after_undo:?}"
    );
    assert_eq!(
        after_undo[4], "",
        "undo should cleanly revert Active Prompt draft back to empty: {after_undo:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn execution_folds_collapse_expand_and_summarize() {
    let mut h = DomainHarness::start().await;
    h.run_command("printf 'f1\\nf2\\nf3\\n'").await;

    // Verify fold levels: Command Header starts fold (>1 => level 1), output lines have level 1, Active Prompt has level 0.
    let fold_levels = h
        .eval_lua(
            "return { vim.fn.foldlevel(1), vim.fn.foldlevel(2), vim.fn.foldlevel(4), vim.fn.foldlevel(5) }",
        )
        .await;
    let levels: Vec<i64> = fold_levels
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert_eq!(levels, vec![1, 1, 1, 0], "unexpected fold levels: {levels:?}");

    // Collapse Execution 1 with `zc` and check nvsh_foldtext() summary.
    h.input("<Esc>1Gzc").await;
    h.pump_for(Duration::from_millis(80)).await;
    let foldclosed = h
        .eval_lua("return vim.fn.foldclosed(1)")
        .await
        .as_i64()
        .unwrap();
    assert_eq!(foldclosed, 1, "Execution 1 should be folded closed");

    let summary = h
        .eval_lua(
            "vim.v.foldstart = 1; vim.v.foldend = 4; return nvsh_foldtext()",
        )
        .await;
    // Direct foldtext check via window display call.
    let foldtext = h
        .eval_lua("return vim.fn.eval('v:lua.nvsh_foldtext()')")
        .await;
    let _ = summary;
    assert!(
        foldtext.as_str().unwrap_or("").contains("printf")
            || foldtext.as_str().unwrap_or("").contains("lines"),
        "expected foldtext summary, got {foldtext:?}"
    );

    // Re-open with `zo`.
    h.input("1Gzo").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.foldclosed(1)")
            .await
            .as_i64()
            .unwrap(),
        -1
    );

    h.shutdown().await;
}

#[tokio::test]
async fn execution_metadata_api_and_decorate_hook_keep_buffer_text_clean() {
    let mut h = DomainHarness::start().await;

    // Register a custom plugin decorator via _G.nvsh.setup.
    h.eval_lua(
        r#"
        _G.test_decorated = {}
        _G.nvsh.setup({
          decorate_execution = function(buf, meta)
            table.insert(_G.test_decorated, { buf = buf, cmd_id = meta.cmd_id, exit_code = meta.exit_code })
          end,
        })
        "#,
    )
    .await;

    h.run_command("echo clean_meta_output").await;

    let meta_ok = h
        .eval_lua(
            r#"
            local buf = vim.api.nvim_get_current_buf()
            local execs = _G.nvsh.get_executions(buf)
            assert(#execs == 1, "expected 1 execution")
            local e = execs[1]
            assert(e.command == "echo clean_meta_output")
            assert(e.exit_code == 0)
            assert(type(e.duration_ms) == "number")
            assert(type(e.cwd) == "string" and #e.cwd > 0)
            assert(#_G.test_decorated >= 1, "decorator hook should have been invoked")
            return true
            "#,
        )
        .await;
    assert_eq!(meta_ok.as_bool(), Some(true));

    // Yanking the Output Block must contain ONLY clean command output (no metadata pollution).
    h.input("<Esc>2Gyio").await;
    h.pump_for(Duration::from_millis(60)).await;
    let yanked = h
        .eval_lua("return vim.fn.getreg('\"')")
        .await
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(yanked, "clean_meta_output\n");

    h.shutdown().await;
}

#[tokio::test]
async fn empty_prompt_enter_advances_to_new_prompt_line_without_polluting_history() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Press <CR> twice on an empty Active Prompt (standard shell behavior).
    h.input("<CR><CR>").await;
    h.pump_for(Duration::from_millis(80)).await;

    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ ", "$ ", ""],
        "pressing Enter on an empty Active Prompt should freeze '$ ' lines and open a fresh prompt below"
    );
    assert!(
        h.rt.history.entries().is_empty(),
        "empty Enter must not pollute HistoryStore"
    );

    // Inline "$ " prefix must sit on the new Active Prompt (row 2), and frozen lines above must be read-only.
    let prefix_row = h
        .eval_lua(&format!(
            r#"
            local ns = vim.api.nvim_get_namespaces().nvsh_prompt_prefix
            local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, 0, -1, {{ details = true }})
            return #marks == 1 and marks[1][2] or -1
            "#
        ))
        .await
        .as_i64()
        .unwrap();
    assert_eq!(prefix_row, 2);

    // Undo in the new Active Prompt must not erase the frozen blank prompt lines above,
    // and frozen blank lines must remain read-only.
    h.input("draft<Esc>uuuuu1Gdd").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(h.buf_lines(sid).await, vec!["$ ", "$ ", ""]);

    // Subsequent commands still execute normally.
    h.input("Gi").await;
    h.pump_for(Duration::from_millis(40)).await;
    h.run_command("echo after_blank_enter").await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ ", "$ ", "$ echo after_blank_enter", "after_blank_enter", ""]
    );

    h.shutdown().await;
}

#[tokio::test]
async fn multiline_bash_auto_indents_and_dedents_in_active_prompt() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // 1. Compound `if ...; then` auto-indents body and auto-dedents `fi`.
    h.input("if true; then<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["if true; then", "  "],
        "newline after `if ...; then` should auto-indent by shiftwidth (2 spaces)"
    );

    // Continuation line (row 1) should carry the non-textual inline "> " continuation indicator.
    let prefix_marks = h
        .eval_lua(&format!(
            r#"
            local ns = vim.api.nvim_get_namespaces().nvsh_prompt_prefix
            local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, 0, -1, {{ details = true }})
            local out = {{}}
            for _, m in ipairs(marks) do
              table.insert(out, {{ m[2], m[4].virt_text[1][1] }})
            end
            return out
            "#
        ))
        .await;
    let marks_arr: Vec<(u64, String)> = prefix_marks
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let a = m.as_array().unwrap();
            (a[0].as_u64().unwrap(), a[1].as_str().unwrap().to_string())
        })
        .collect();
    assert_eq!(
        marks_arr,
        vec![(0, "$ ".to_string()), (1, "> ".to_string())],
        "multi-line Active Prompt should align continuation lines with inline '> '"
    );

    // Body line keeps indent; typing `fi` auto-dedents back to column 0.
    h.input("echo indented_ok<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["if true; then", "  echo indented_ok", "  "]
    );

    h.input("fi").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["if true; then", "  echo indented_ok", "fi"],
        "typing closing keyword `fi` must auto-dedent to match `if`"
    );

    // Submitting executes the multi-line command cleanly.
    h.input("<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
            && rt.history.entries().len() == 1
    })
    .await
    .expect("multiline if executed");
    h.pump_for(Duration::from_millis(80)).await;
    assert!(
        h.buf_lines(sid).await.iter().any(|l| l == "indented_ok"),
        "expected multiline if output: {:?}",
        h.buf_lines(sid).await
    );

    // 2. Unclosed quoted string must NOT inject indentation spaces into the string literal.
    h.input("printf '%s\\n' \"lineA<CR>lineB\"").await;
    h.pump_for(Duration::from_millis(80)).await;
    let lines = h.buf_lines(sid).await;
    assert_eq!(
        lines.last().map(|s| s.as_str()),
        Some("lineB\""),
        "inside an unclosed quoted string, newline must not insert leading spaces: {lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn replay_and_pipe_with_unsent_draft_keep_history_above_writable_bottom_prompt() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("echo replay_seed").await;
    h.run_command("echo other_seed").await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "$ echo replay_seed",
            "replay_seed",
            "$ echo other_seed",
            "other_seed",
            "",
        ]
    );

    // 1. Type an unsent draft in Active Prompt, then replay historical Execution 1 via Normal <CR>.
    h.input("echo unsent_draft").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "$ echo replay_seed",
            "replay_seed",
            "$ echo other_seed",
            "other_seed",
            "echo unsent_draft",
        ]
    );

    h.input("<Esc>1G<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
            && rt.history.entries().last().map(|s| s.as_str()) == Some("echo replay_seed")
    })
    .await
    .expect("replayed command finished");
    h.pump_for(Duration::from_millis(80)).await;

    // The replayed Execution must sit strictly ABOVE the bottom Active Prompt, which restores
    // the user's unsent draft text and stays writable.
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "$ echo replay_seed",
            "replay_seed",
            "$ echo other_seed",
            "other_seed",
            "$ echo replay_seed",
            "replay_seed",
            "echo unsent_draft",
        ],
        "replaying while Active Prompt has draft text must keep new Execution above restored bottom prompt"
    );

    // Historical lines (rows 0..5) must remain read-only while row 6 holds the "$ " prompt prefix.
    let prefix_rows = h
        .eval_lua(&format!(
            r#"
            local ns = vim.api.nvim_get_namespaces().nvsh_prompt_prefix
            local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, 0, -1, {{ details = true }})
            local out = {{}}
            for _, m in ipairs(marks) do
              table.insert(out, {{ m[2], m[4].virt_text[1][1] }})
            end
            return out
            "#
        ))
        .await;
    let marks_arr: Vec<(u64, String)> = prefix_rows
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let a = m.as_array().unwrap();
            (a[0].as_u64().unwrap(), a[1].as_str().unwrap().to_string())
        })
        .collect();
    assert_eq!(
        marks_arr,
        vec![(6, "$ ".to_string())],
        "restored Active Prompt must be strictly the last block with inline '$ ' prefix"
    );

    h.input("<Esc>1Gdd5Gdd").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "$ echo replay_seed",
            "replay_seed",
            "$ echo other_seed",
            "other_seed",
            "$ echo replay_seed",
            "replay_seed",
            "echo unsent_draft",
        ],
        "both original and replayed historical Executions must remain read-only"
    );

    // Restored Active Prompt must be writable and executable!
    h.input("GA_executed<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
            && rt.history.entries().last().map(|s| s.as_str())
                == Some("echo unsent_draft_executed")
    })
    .await
    .expect("restored draft executed");
    h.pump_for(Duration::from_millis(80)).await;
    assert!(
        h.buf_lines(sid).await.iter().any(|l| l == "unsent_draft_executed"),
        "expected output from restored draft execution: {:?}",
        h.buf_lines(sid).await
    );

    // 2. Multi-line draft stashed across :NvshPipe must also restore intact at the bottom.
    h.input("if true; then<M-CR>  echo ml_draft").await;
    h.pump_for(Duration::from_millis(80)).await;
    let pre_pipe = h.buf_lines(sid).await;
    assert_eq!(
        &pre_pipe[pre_pipe.len() - 2..],
        &["if true; then", "  echo ml_draft"]
    );

    h.input("<Esc>:2,2NvshPipe tr a-z A-Z<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
            && rt.history.entries().last().map(|s| s.as_str()) == Some("tr a-z A-Z")
    })
    .await
    .expect("NvshPipe finished");
    h.pump_for(Duration::from_millis(80)).await;

    let post_pipe = h.buf_lines(sid).await;
    let n = post_pipe.len();
    assert_eq!(
        &post_pipe[n - 4..],
        &[
            "$ tr a-z A-Z",
            "REPLAY_SEED",
            "if true; then",
            "  echo ml_draft",
        ],
        ":NvshPipe with multi-line unsent draft must place new Execution above restored multi-line prompt"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn ansi16_output_uses_terminal_color_theme_and_refreshes_on_colorscheme() {
    let mut h = DomainHarness::start().await;

    // Ensure vanilla Neovim state with no terminal_color overrides.
    h.eval_lua("vim.g.terminal_color_4 = nil; vim.g.terminal_color_12 = nil")
        .await;
    h.run_command("printf '\\033[1;34mblue\\033[0m \\033[38;2;10;20;30mrgb\\033[0m\\n'")
        .await;

    let default_hl = h
        .eval_lua(
            r#"
            local b = vim.api.nvim_get_hl(0, { name = "NvshAnsi_i4_n_1_0_0_0_0", link = false })
            local r = vim.api.nvim_get_hl(0, { name = "NvshAnsi_x0a141e_n_0_0_0_0_0", link = false })
            return { b.fg, b.ctermfg, b.bold, r.fg }
            "#,
        )
        .await;
    let arr = default_hl.as_array().unwrap();
    assert_eq!(
        arr[0].as_u64(),
        Some(0x7aa2f7),
        "unset terminal_color_4 must fall back to #7AA2F7 (not #0000EE): {arr:?}"
    );
    assert_eq!(arr[1].as_u64(), Some(4));
    assert_eq!(arr[2].as_bool(), Some(true));
    assert_eq!(arr[3].as_u64(), Some(0x0a141e));

    // Simulate runtime `:colorscheme`: `:hi clear` wipes highlights, theme sets terminal_color_4,
    // and Neovim fires `ColorScheme` so cached ANSI highlights refresh and RGB spans survive.
    h.eval_lua(
        r##"
        vim.cmd("hi clear")
        vim.g.terminal_color_4 = "#336699"
        vim.g.terminal_color_12 = "#abcdef"
        vim.api.nvim_exec_autocmds("ColorScheme", {})
        "##,
    )
    .await;

    let reloaded_hl = h
        .eval_lua(
            r#"
            local b = vim.api.nvim_get_hl(0, { name = "NvshAnsi_i4_n_1_0_0_0_0", link = false })
            local r = vim.api.nvim_get_hl(0, { name = "NvshAnsi_x0a141e_n_0_0_0_0_0", link = false })
            return { b.fg, b.ctermfg, r.fg }
            "#,
        )
        .await;
    let reloaded = reloaded_hl.as_array().unwrap();
    assert_eq!(reloaded[0].as_u64(), Some(0x336699));
    assert_eq!(reloaded[1].as_u64(), Some(4));
    assert_eq!(reloaded[2].as_u64(), Some(0x0a141e));

    // Newly executed bright blue output picks up pre-set vim.g.terminal_color_12 immediately.
    h.run_command("printf '\\033[94mbright\\033[0m\\n'").await;
    let bright_hl = h
        .eval_lua(
            r#"
            local bb = vim.api.nvim_get_hl(0, { name = "NvshAnsi_i12_n_0_0_0_0_0", link = false })
            return { bb.fg, bb.ctermfg }
            "#,
        )
        .await;
    let bright = bright_hl.as_array().unwrap();
    assert_eq!(bright[0].as_u64(), Some(0xabcdef));
    assert_eq!(bright[1].as_u64(), Some(12));

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_command_and_dynamic_ps1_update_active_prompt_virt_text() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // `PROMPT_COMMAND` increments a counter without clobbering `$?`, and two-line `PS1`
    // renders top line via `virt_lines_above` and bottom prefix via inline `virt_text`.
    h.run_command("PC=0; PROMPT_COMMAND='PC=$((PC + 1))'; PS1=$'top\\n[v:$PC] > '").await;
    h.pump_for(Duration::from_millis(80)).await;

    let ext = h
        .eval_lua(
            r#"
            local ns = vim.api.nvim_get_namespaces()["nvsh_prompt_prefix"]
            local marks = vim.api.nvim_buf_get_extmarks(vim.api.nvim_get_current_buf(), ns, 0, -1, { details = true })
            local d = marks[#marks][4]
            return {
              vt = d.virt_text and d.virt_text[1] and d.virt_text[1][1] or "",
              vl = d.virt_lines and d.virt_lines[1] and d.virt_lines[1][1] and d.virt_lines[1][1][1] or "",
              above = d.virt_lines_above == true,
            }
            "#,
        )
        .await;
    assert_eq!(ext["vl"].as_str(), Some("top"));
    assert_eq!(ext["above"].as_bool(), Some(true));
    assert!(
        ext["vt"].as_str().unwrap_or("").starts_with("[v:"),
        "expected dynamic PS1 prefix, got {ext:?}"
    );

    // Non-zero exit status is preserved across PROMPT_COMMAND.
    h.run_command("false").await;
    h.run_command("echo STATUS=$?").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "STATUS=1"),
        "PROMPT_COMMAND must preserve $?=1: {lines:?}"
    );

    // Unsetting PS1 restores the default `$ ` prefix cleanly.
    h.run_command("unset PS1 PROMPT_COMMAND").await;
    h.pump_for(Duration::from_millis(80)).await;
    let reset_vt = h
        .eval_lua(
            r#"
            local ns = vim.api.nvim_get_namespaces()["nvsh_prompt_prefix"]
            local marks = vim.api.nvim_buf_get_extmarks(vim.api.nvim_get_current_buf(), ns, 0, -1, { details = true })
            return marks[#marks][4].virt_text[1][1]
            "#,
        )
        .await;
    assert_eq!(reset_vt.as_str(), Some("$ "));

    h.shutdown().await;
}

#[tokio::test]
async fn csi_cursor_up_rewinds_output_block_without_touching_header() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("printf 'step1\\nstep2\\n\\033[2Adone1\\ndone2\\n'")
        .await;
    let lines = h.buf_lines(sid).await;
    assert_eq!(
        lines,
        vec![
            "$ printf 'step1\\nstep2\\n\\033[2Adone1\\ndone2\\n'",
            "done1",
            "done2",
            "",
        ],
        "CSI 2A should overwrite the last two output lines in place: {lines:?}"
    );

    // Rewinding past the start of the output block clamps cleanly to block start.
    h.run_command("printf 'only1\\n\\033[5Areplaced\\n'").await;
    let lines = h.buf_lines(sid).await;
    assert_eq!(
        &lines[lines.len() - 3..],
        &["$ printf 'only1\\n\\033[5Areplaced\\n'", "replaced", ""],
        "rewind must never cross above the current output block start: {lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn frozen_history_and_blank_blocks_preserve_dynamic_ps1_snapshot() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Set a multi-line colored PS1.
    h.run_command(r#"PS1=$'\033[36mproj-a\033[0m\n\033[32m❯\033[0m '"#)
        .await;
    h.pump_for(Duration::from_millis(120)).await;

    // Blank Enter freezes proj-a snapshot without literal "$ ".
    h.input("<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    h.input("i").await;
    h.pump_for(Duration::from_millis(40)).await;

    // Command 1 freezes proj-a snapshot.
    h.run_command("echo first_cmd").await;

    // Switch PS1 to proj-b and run Command 2.
    h.run_command(r#"PS1=$'\033[35mproj-b\033[0m\n\033[33m»\033[0m '"#)
        .await;
    h.pump_for(Duration::from_millis(120)).await;
    h.run_command("echo second_cmd").await;

    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "echo first_cmd"),
        "expected raw command text without '$ ' prefix: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "echo second_cmd"),
        "expected raw command text without '$ ' prefix: {lines:?}"
    );

    let marks_summary = h
        .eval_lua(
            r#"
            local buf = vim.api.nvim_get_current_buf()
            local ns = vim.api.nvim_get_namespaces().nvsh_history_prompt
            local marks = vim.api.nvim_buf_get_extmarks(buf, ns, 0, -1, { details = true })
            local out = {}
            for _, m in ipairs(marks) do
              local d = m[4] or {}
              local vt = ""
              if d.virt_text then
                for _, c in ipairs(d.virt_text) do vt = vt .. c[1] end
              end
              local vl = ""
              if d.virt_lines and d.virt_lines[1] then
                for _, c in ipairs(d.virt_lines[1]) do vl = vl .. c[1] end
              end
              table.insert(out, m[2] .. "|" .. vl .. "|" .. vt)
            end
            return table.concat(out, "\n")
            "#,
        )
        .await
        .as_str()
        .unwrap_or("")
        .to_string();

    let entries: Vec<&str> = marks_summary.lines().collect();
    assert!(
        entries.iter().filter(|e| e.contains("|proj-a|❯ ")).count() >= 2,
        "expected blank + first_cmd history prompts to keep proj-a/❯ : {marks_summary:?}"
    );
    assert!(
        entries.iter().any(|e| e.contains("|proj-b|» ")),
        "expected second_cmd history prompt to keep proj-b/» : {marks_summary:?}"
    );

    // Normal-mode replay on `echo first_cmd` re-runs the exact command.
    let first_row1 = lines
        .iter()
        .position(|l| l == "echo first_cmd")
        .expect("echo first_cmd row")
        + 1;
    h.input(&format!("<Esc>{first_row1}G<CR>")).await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_none_or(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
    })
    .await
    .expect("replayed command idle");
    h.pump_for(Duration::from_millis(80)).await;
    let after_replay = h.buf_lines(sid).await;
    assert!(
        after_replay.iter().filter(|l| *l == "first_cmd").count() >= 2,
        "expected Normal-mode <CR> replay of `echo first_cmd` to succeed: {after_replay:?}"
    );

    // :NvshClear removes all frozen history prompt extmarks.
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let remaining = h
        .eval_lua(
            r#"
            local buf = vim.api.nvim_get_current_buf()
            local ns = vim.api.nvim_get_namespaces().nvsh_history_prompt
            return #vim.api.nvim_buf_get_extmarks(buf, ns, 0, -1, {})
            "#,
        )
        .await
        .as_u64()
        .unwrap_or(99);
    assert_eq!(remaining, 0, "NvshClear must clear nvsh_history_prompt marks");

    h.shutdown().await;
}

#[tokio::test]
async fn transparent_normal_highlight_preserves_terminal_default_background() {
    let mut h = DomainHarness::start().await;

    // Default Neovim Normal highlight defines an opaque background (#14161b).
    assert!(!h.rt.grid.transparent_bg());

    // Switching Normal to guibg=NONE notifies Rust so default cells resolve to bg=None
    // instead of ext_linegrid's synthetic #000000 fallback.
    h.eval_lua(
        r##"
        vim.api.nvim_set_hl(0, "Normal", { fg = "#c8d3f5" })
        vim.cmd("doautocmd ColorScheme")
        "##,
    )
    .await;
    h.pump_until(Duration::from_secs(2), |rt| rt.grid.transparent_bg())
        .await
        .expect("grid should switch to transparent_bg=true");
    let screen = h.rt.grid.composite();
    assert!(
        screen.cells.iter().any(|c| c.bg.is_none()),
        "expected default cells to emit bg=None when Normal.bg is unset"
    );

    // Restoring an explicit opaque Normal.bg switches transparent_bg back to false.
    h.eval_lua(
        r##"
        vim.api.nvim_set_hl(0, "Normal", { fg = "#c8d3f5", bg = "#222436" })
        vim.cmd("doautocmd ColorScheme")
        "##,
    )
    .await;
    h.pump_until(Duration::from_secs(2), |rt| {
        !rt.grid.transparent_bg() && rt.grid.default_bg() == Some((0x22, 0x24, 0x36))
    })
    .await
    .expect("grid should switch back to opaque #222436");
    let opaque = h.rt.grid.composite();
    assert!(
        opaque.cells.iter().any(|c| c.bg == Some((0x22, 0x24, 0x36))),
        "expected default cells to use restored Normal.bg #222436"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn insert_mode_up_down_stays_in_active_prompt_and_steps_history() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("echo hist_one").await;
    h.run_command("echo hist_two").await;

    let before_lines = h.buf_lines(sid).await;
    let prompt_row1 = before_lines.len();

    // Ensure Insert mode on Active Prompt first line and press <Up>: must step history, stay in Insert mode & prompt.
    if h.eval_lua("return vim.fn.mode()").await.as_str() != Some("i") {
        h.input("i").await;
        h.pump_for(Duration::from_millis(20)).await;
    }
    h.input("<Up>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let (mode, row1, text) = (
        h.eval_lua("return vim.fn.mode()").await.as_str().unwrap().to_string(),
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]").await.as_u64().unwrap() as usize,
        h.buf_lines(sid).await.last().cloned().unwrap_or_default(),
    );
    assert_eq!(mode, "i", "Up at prompt top must keep Insert mode");
    assert!(row1 >= prompt_row1, "Up escaped into read-only history row {row1} < {prompt_row1}");
    assert_eq!(text, "echo hist_two");

    // Second <Up> steps further back; <Down> steps forward to hist_two, then back to empty draft.
    h.input("<Up>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(h.buf_lines(sid).await.last().map(String::as_str), Some("echo hist_one"));
    assert_eq!(h.eval_lua("return vim.fn.mode()").await.as_str(), Some("i"));

    h.input("<Down>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(h.buf_lines(sid).await.last().map(String::as_str), Some("echo hist_two"));

    h.input("<Down>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(h.buf_lines(sid).await.last().map(String::as_str), Some(""));
    assert_eq!(h.eval_lua("return vim.fn.mode()").await.as_str(), Some("i"));

    // Multi-line Active Prompt: <Up> from line 2 moves to line 1 (NOT history); <Up> from line 1 steps history.
    h.input("echo line1<S-CR>echo line2").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("<Up>").await;
    h.pump_for(Duration::from_millis(60)).await;
    let lines = h.buf_lines(sid).await;
    assert_eq!(&lines[prompt_row1 - 1..], &["echo line1", "echo line2"]);
    assert_eq!(h.eval_lua("return vim.fn.mode()").await.as_str(), Some("i"));
    assert_eq!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]").await.as_u64(),
        Some(prompt_row1 as u64),
        "Up from line 2 of multiline prompt must move to line 1"
    );

    // Pressing <Up> from line 1 now steps history instead of escaping into read-only buffer.
    h.input("<Up>").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(h.eval_lua("return vim.fn.mode()").await.as_str(), Some("i"));
    assert_eq!(h.buf_lines(sid).await.last().map(String::as_str), Some("echo hist_two"));
    assert!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]").await.as_u64().unwrap() as usize
            >= prompt_row1,
        "Up from multiline prompt line 1 must not enter read-only history"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn upward_deletes_and_ex_mutations_preserve_immutable_history_without_recursion() {
    let mut h = DomainHarness::start().await;
    h.run_command("echo AlphaLine").await;
    h.run_command("echo BetaLine").await;

    let baseline = h.current_lines().await;
    assert_eq!(
        baseline,
        vec![
            "$ echo AlphaLine",
            "AlphaLine",
            "$ echo BetaLine",
            "BetaLine",
            ""
        ]
    );

    // #3: dk and dgg from Active Prompt must not overflow stack or delete history.
    h.input("<Esc>Gdk").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        &h.current_lines().await[..4],
        &baseline[..4],
        "dk from Active Prompt must restore immutable history"
    );

    h.input("<Esc>Gdgg").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        &h.current_lines().await[..4],
        &baseline[..4],
        "dgg from Active Prompt must restore immutable history"
    );

    // #4: gu1G (same line count) and :2d (line deletion) must restore immutable history.
    h.input("<Esc>Ggu1G").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        &h.current_lines().await[..4],
        &baseline[..4],
        "gu1G must restore original casing of immutable history"
    );

    h.input("<Esc>:2d<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        &h.current_lines().await[..4],
        &baseline[..4],
        ":2d must restore deleted immutable history line"
    );

    // Session stays responsive after all blocked mutations.
    h.input("<Esc>GA").await;
    h.run_command("echo still_works").await;
    assert!(
        h.current_lines().await.iter().any(|l| l == "still_works"),
        "session must stay alive after blocked upward mutations"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_undo_survives_background_append_output() {
    let mut h = DomainHarness::start().await;
    h.run_command("echo base_line").await;

    // Type draft text in Active Prompt, then simulate background append_output via bridge.
    h.input("my_draft").await;
    h.pump_for(Duration::from_millis(80)).await;
    let sid = h.current_buf().await;
    h.eval_lua(&format!(
        r#"
        local sess = require("nvsh.state").sessions[{sid}]
        local cmd_id = sess.exec_order[1]
        _G.nvsh_bridge.append_output({sid}, cmd_id, {{ {{ "bg_extra", {{}} }} }}, 0)
        return true
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(80)).await;

    // Undo in Active Prompt must still revert `my_draft` back to empty!
    h.input("<Esc>u").await;
    h.pump_for(Duration::from_millis(80)).await;
    let lines = h.current_lines().await;
    assert_eq!(
        lines.last().map(String::as_str),
        Some(""),
        "Active Prompt undo must survive background append_output: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "bg_extra"),
        "background output must remain intact: {lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn running_guards_reject_concurrent_submit_and_clear() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;
    h.run_command("echo seed_cmd").await;

    // Start a long-running command so lifecycle == "running".
    h.input("sleep 10<CR>").await;
    h.pump_for(Duration::from_millis(200)).await;

    let before = h
        .eval_lua(&format!(
            r#"
            local sess = require("nvsh.state").sessions[{sid}]
            return {{ lifecycle = sess.lifecycle, running_cmd_id = sess.running_cmd_id, ap = sess.active_prompt_id }}
            "#
        ))
        .await;
    assert_eq!(before["lifecycle"].as_str(), Some("running"));
    let orig_cmd_id = before["running_cmd_id"].as_u64().expect("running_cmd_id set");

    // #9: Normal <CR> replay on line 1 and :NvshPipe must NOT overwrite running_cmd_id.
    h.input("<Esc>gg<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("<Esc>:1,1NvshPipe cat<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;

    // #10: :NvshClear during Running must NOT reset lifecycle to "idle".
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;

    let after = h
        .eval_lua(&format!(
            r#"
            local sess = require("nvsh.state").sessions[{sid}]
            return {{ lifecycle = sess.lifecycle, running_cmd_id = sess.running_cmd_id, ap = sess.active_prompt_id }}
            "#
        ))
        .await;
    assert_eq!(after["lifecycle"].as_str(), Some("running"));
    assert_eq!(after["running_cmd_id"].as_u64(), Some(orig_cmd_id));
    assert!(after["ap"].is_nil());

    // Interrupt running command cleanly.
    h.send_key(
        crossterm::event::KeyCode::Char('c'),
        crossterm::event::KeyModifiers::CONTROL,
    )
    .await;
    h.pump_for(Duration::from_millis(250)).await;
    h.shutdown().await;
}
