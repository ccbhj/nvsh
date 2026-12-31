mod common;

use std::time::Duration;

use common::DomainHarness;

#[tokio::test]
async fn execution_jump_brackets_and_jump_list() {
    let mut h = DomainHarness::start().await;
    h.run_command("echo exec_one").await;
    h.run_command("echo exec_two").await;
    h.run_command("echo exec_three").await;

    // Buffer lines (1-indexed):
    // 1: "$ echo exec_one", 2: "exec_one"
    // 3: "$ echo exec_two", 4: "exec_two"
    // 5: "$ echo exec_three", 6: "exec_three"
    // 7: "$ "
    h.input("<Esc>7G[[").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]")
            .await
            .as_u64()
            .unwrap(),
        5,
        "[[ from Active Prompt should jump to last Execution Command Header"
    );

    h.input("[[").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]")
            .await
            .as_u64()
            .unwrap(),
        3
    );

    h.input("]]").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]")
            .await
            .as_u64()
            .unwrap(),
        5
    );

    // Jump List (<C-o>) should return to previous jump mark (line 3).
    h.input("<C-o>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.api.nvim_win_get_cursor(0)[1]")
            .await
            .as_u64()
            .unwrap(),
        3,
        "<C-o> should jump back via Jump List"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn shell_text_objects_cover_output_command_argument_and_pipeline() {
    let mut h = DomainHarness::start().await;
    h.run_command("printf 'outA\\noutB\\n' | cat").await;

    // io / ao on Output Block
    h.input("<Esc>2Gyio").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('\"')")
            .await
            .as_str()
            .unwrap(),
        "outA\noutB\n"
    );

    h.input("2Gyao").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('\"')")
            .await
            .as_str()
            .unwrap(),
        "$ printf 'outA\\noutB\\n' | cat\noutA\noutB\n"
    );

    // ic / ac on Command Header (line 1)
    h.input("1Gyic").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('\"')")
            .await
            .as_str()
            .unwrap(),
        "printf 'outA\\noutB\\n' | cat"
    );

    h.input("1Gyac").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('\"')")
            .await
            .as_str()
            .unwrap(),
        "$ printf 'outA\\noutB\\n' | cat\n"
    );

    // ia / aa on quoted shell argument in Active Prompt
    h.input("Giecho 'hello world' | tr a-z A-Z<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    // Place cursor inside 'hello world' (col 10)
    h.input("010lyia").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('\"')")
            .await
            .as_str()
            .unwrap(),
        "'hello world'"
    );

    // ip on second pipeline segment ("tr a-z A-Z")
    h.input("$\"byip").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua("return vim.fn.getreg('b')")
            .await
            .as_str()
            .unwrap(),
        "tr a-z A-Z"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn pipe_filter_feeds_readonly_output_selection_into_new_execution() {
    let mut h = DomainHarness::start().await;
    h.run_command("printf 'alpha\\nbeta_match\\ngamma\\n'").await;

    // Lines 2..4 are the read-only Output Block.
    // Visually select lines 2..4 (`2GV2j`) and press `!` -> prefills `:'<,'>NvshPipe `, then run `grep beta`.
    h.input("<Esc>2GV2j!grep beta<CR>").await;
    h.pump_for(Duration::from_millis(350)).await;

    let lines = h.current_lines().await;
    // Original Output Block must remain untouched (ADR-0002).
    assert_eq!(lines[1], "alpha");
    assert_eq!(lines[2], "beta_match");
    assert_eq!(lines[3], "gamma");
    // New Execution appended at bottom contains ONLY the filtered result.
    assert_eq!(
        lines[lines.len() - 2],
        "beta_match",
        "expected Pipe Filter result in new Execution at bottom: {lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn quickfix_list_populates_diagnostics_from_output_block() {
    let mut h = DomainHarness::start().await;
    h.run_command("printf 'src/lib.rs:1:1: sample diagnostic message\\n'")
        .await;

    h.input("<Esc>2G:NvshQuickfix<CR>").await;
    h.pump_for(Duration::from_millis(100)).await;

    let qf_ok = h
        .eval_lua(
            r#"
            local qf = vim.fn.getqflist()
            assert(#qf >= 1, "expected quickfix entries")
            assert(qf[1].lnum == 1, "expected line 1")
            assert(qf[1].text:find("sample diagnostic message", 1, true) ~= nil)
            return true
            "#,
        )
        .await;
    assert_eq!(qf_ok.as_bool(), Some(true));

    h.shutdown().await;
}

#[tokio::test]
async fn execution_diff_opens_readonly_side_by_side_diff_windows() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;
    h.run_command("printf 'same\\nleft_only\\n'").await;
    h.run_command("printf 'same\\nright_only\\n'").await;
    let before_s1 = h.buf_lines(s1).await;

    // :NvshDiff compares the last two Executions side-by-side.
    h.input("<Esc>:NvshDiff<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;

    let diff_ok = h
        .eval_lua(
            r#"
            local diff_wins = {}
            for _, w in ipairs(vim.api.nvim_list_wins()) do
              if vim.wo[w].diff then
                local b = vim.api.nvim_win_get_buf(w)
                table.insert(diff_wins, {
                  modifiable = vim.bo[b].modifiable,
                  lines = vim.api.nvim_buf_get_lines(b, 0, -1, false),
                })
              end
            end
            assert(#diff_wins == 2, "expected 2 diff windows, got " .. #diff_wins)
            assert(diff_wins[1].modifiable == false and diff_wins[2].modifiable == false)
            local combined = table.concat(diff_wins[1].lines, "\n") .. "\n" .. table.concat(diff_wins[2].lines, "\n")
            assert(combined:find("left_only", 1, true) ~= nil)
            assert(combined:find("right_only", 1, true) ~= nil)
            return true
            "#,
        )
        .await;
    assert_eq!(diff_ok.as_bool(), Some(true));

    // Original Session Buffer must remain unaltered.
    assert_eq!(h.buf_lines(s1).await, before_s1);

    h.shutdown().await;
}

#[tokio::test]
async fn viewport_clear_preserves_executions_while_history_purge_clears_them() {
    let mut h = DomainHarness::start().await;

    // Simulate user config (`--use-user-nvim`) setting a large global scrolloff.
    h.eval_lua("vim.o.scrolloff = 8").await;

    h.run_command("echo keep_across_clear_1").await;
    h.run_command("echo keep_across_clear_2").await;
    h.run_command("clear").await;
    h.pump_for(Duration::from_millis(80)).await;

    // Viewport Clear (`clear`) must preserve historical Executions AND scroll Active Prompt to top of window!
    let lines_after_viewport_clear = h.current_lines().await;
    assert!(
        lines_after_viewport_clear
            .iter()
            .any(|l| l == "keep_across_clear_1"),
        "Viewport Clear must preserve Executions: {lines_after_viewport_clear:?}"
    );
    let view = h
        .eval_lua("return { vim.fn.line('w0'), vim.fn.line('$') }")
        .await;
    let w0 = view.as_array().unwrap()[0].as_u64().unwrap();
    let last_lnum = view.as_array().unwrap()[1].as_u64().unwrap();
    assert_eq!(
        w0, last_lnum,
        "running `clear` must scroll the newly opened Active Prompt to row 1 (even with global scrolloff=8)"
    );

    // Insert-mode <C-l> must also scroll Active Prompt to row 1 while preserving history.
    h.run_command("echo before_ctrl_l").await;
    h.input("<C-l>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let view_ctrl_l = h
        .eval_lua("return { vim.fn.line('w0'), vim.fn.line('$') }")
        .await;
    assert_eq!(
        view_ctrl_l.as_array().unwrap()[0].as_u64().unwrap(),
        view_ctrl_l.as_array().unwrap()[1].as_u64().unwrap(),
        "Insert-mode <C-l> must scroll Active Prompt to top of window"
    );

    // History Purge (`:NvshClear`) discards all past Executions and leaves only an empty Active Prompt.
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let lines_after_purge = h.current_lines().await;
    assert_eq!(lines_after_purge, vec![""]);

    h.shutdown().await;
}

#[tokio::test]
async fn synchronous_macro_works_cleanly_in_active_prompt() {
    let mut h = DomainHarness::start().await;

    // Type 3 words in Active Prompt, record macro `q` that wraps a word in quotes, replay `@q` twice.
    h.input("echo one two three<Esc>02l").await;
    h.pump_for(Duration::from_millis(50)).await;
    // Move to "one", record macro `qa`: surround word with quotes and move to next word.
    h.input("wqa\"<Esc>ea\"<Esc>wq").await;
    // Wait — easier deterministic synchronous macro: uppercase each word with `gUiw` then `w`.
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(60)).await;

    h.input("echo foo bar baz<Esc>0w").await;
    h.pump_for(Duration::from_millis(40)).await;
    // Record macro `qa`: uppercase word (`gUiw`) and advance to next word (`w`).
    h.input("qagUiwwq@a@a").await;
    h.pump_for(Duration::from_millis(80)).await;

    let lines = h.current_lines().await;
    assert_eq!(lines, vec!["echo FOO BAR BAZ"]);

    h.shutdown().await;
}

#[tokio::test]
async fn history_builtin_and_bang_expansion_share_history_store() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("echo alpha beta").await;
    h.run_command("echo !$").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "beta"),
        "expected `!$` expansion to output beta: {lines:?}"
    );

    h.run_command("^beta^gamma").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "gamma"),
        "expected `^beta^gamma` substitution to output gamma: {lines:?}"
    );

    h.run_command("history").await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l.contains("echo alpha beta")),
        "expected `history` builtin to list shared entries: {lines:?}"
    );

    h.shutdown().await;
}
