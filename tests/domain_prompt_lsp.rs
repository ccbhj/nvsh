mod common;

use std::time::Duration;

use common::DomainHarness;
use nvsh::types::SessionLifecycle;

fn make_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nvsh_prompt_lsp_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Helper: return `(row0, virt_text)` for the Active Prompt inline `$ ` prefix extmark, if present.
async fn prompt_prefix_extmark(h: &mut DomainHarness, buf: u64) -> Option<(u64, String)> {
    let code = format!(
        r#"
        local ns = vim.api.nvim_get_namespaces().nvsh_prompt_prefix
        if not ns then return vim.NIL end
        local marks = vim.api.nvim_buf_get_extmarks({buf}, ns, 0, -1, {{ details = true }})
        if #marks == 0 then return vim.NIL end
        local m = marks[1]
        local vt = m[4] and m[4].virt_text and m[4].virt_text[1] and m[4].virt_text[1][1] or ""
        return {{ m[2], vt, m[4] and m[4].virt_text_pos or "" }}
        "#
    );
    let val = h.eval_lua(&code).await;
    let arr = val.as_array()?;
    let row = arr.first()?.as_u64()?;
    let text = arr.get(1)?.as_str()?.to_string();
    let pos = arr.get(2)?.as_str()?;
    assert_eq!(pos, "inline", "prompt prefix extmark must use inline pos");
    Some((row, text))
}

#[tokio::test]
async fn active_prompt_prefix_cannot_be_deleted_in_normal_visual_or_insert_mode() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Initial empty Active Prompt has "" buffer text and inline "$ " extmark at row 0.
    assert_eq!(h.buf_lines(sid).await, vec![""]);
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((0, "$ ".to_string())));

    // Run one command so there is read-only history above Active Prompt (row 2).
    h.run_command("echo guard_history").await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ echo guard_history", "guard_history", ""]
    );
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    // Type text in Insert mode, then hammer Normal-mode delete/change operators: x, X, d0, dd, cc, S, Visual Vd, 1GVGd.
    h.input("hello world<Esc>0x$d0").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    h.input("ialpha beta<Esc>dd").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ echo guard_history", "guard_history", ""],
        "dd on single-line Active Prompt must clear text without deleting into read-only history"
    );
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    h.input("igamma<Esc>cc<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    h.input("idelta<Esc>S<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    // Visual line delete on Active Prompt + full-buffer Visual delete attempt (1GVGd).
    h.input("iepsilon<Esc>Vd").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ echo guard_history", "guard_history", ""]
    );
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    h.input("1GVGd").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ echo guard_history", "guard_history", ""],
        "1GVGd must not delete read-only history or the Active Prompt"
    );
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    // Insert-mode <BS>/<C-u>/<C-w> at col 0 must never merge into history or drop "$ ".
    h.input("G$i<BS><C-h><C-w><C-u><Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["$ echo guard_history", "guard_history", ""]
    );
    assert_eq!(prompt_prefix_extmark(&mut h, sid).await, Some((2, "$ ".to_string())));

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_completes_live_session_commands_aliases_functions_vars_and_cwd_paths() {
    let dir1 = make_temp_dir("comp_s1");
    let dir2 = make_temp_dir("comp_s2");
    std::fs::write(dir1.join("alpha_only_s1.txt"), "one").unwrap();
    std::fs::create_dir(dir1.join("sub_only_s1")).unwrap();
    std::fs::write(dir2.join("beta_only_s2.txt"), "two").unwrap();

    let mut h =
        DomainHarness::start_with_options(Some(dir1.to_string_lossy().into_owned()), None).await;
    let sid1 = h.current_buf().await;

    // Define session-live alias, function, and exported env var in Session 1.
    h.run_command("alias mynvshalias='echo hi'").await;
    h.run_command("mynvshfn() { echo fn; }").await;
    h.run_command("export MY_NVSH_TOKEN_VAR=tok_val_123").await;

    // Helper to issue a real vim.lsp client request("textDocument/completion") through the attached nvsh_lsp client.
    async fn lsp_complete_labels(h: &mut DomainHarness, buf: u64, prompt_text: &str) -> Vec<String> {
        let escaped = prompt_text.replace('\\', "\\\\").replace('"', "\\\"");
        let setup_lua = format!(
            r#"
            _G._test_comp_done = false
            _G._test_comp_labels = {{}}
            local lc = vim.api.nvim_buf_line_count({buf})
            vim.api.nvim_buf_set_lines({buf}, lc - 1, lc, false, {{ "{escaped}" }})
            local clients = vim.lsp.get_clients({{ bufnr = {buf}, name = "nvsh_lsp" }})
            assert(#clients == 1, "expected nvsh_lsp client attached")
            local client = clients[1]
            local row0 = lc - 1
            local col = #"{escaped}"
            client:request("textDocument/completion", {{
              textDocument = {{ uri = vim.uri_from_bufnr({buf}) }},
              position = {{ line = row0, character = col }},
            }}, function(err, res)
              if not err and res then
                local items = res.items or res
                for _, item in ipairs(items) do
                  table.insert(_G._test_comp_labels, item.label)
                end
              end
              _G._test_comp_done = true
            end, {buf})
            "#
        );
        h.eval_lua(&setup_lua).await;
        for _ in 0..40 {
            h.pump_for(Duration::from_millis(25)).await;
            if h.eval_lua("return _G._test_comp_done")
                .await
                .as_bool()
                .unwrap_or(false)
            {
                break;
            }
        }
        assert!(
            h.eval_lua("return _G._test_comp_done")
                .await
                .as_bool()
                .unwrap_or(false),
            "timed out waiting for LSP completion on {prompt_text:?}"
        );
        h.eval_lua("return _G._test_comp_labels")
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    let cmd_labels = lsp_complete_labels(&mut h, sid1, "mynvsh").await;
    assert!(
        cmd_labels.iter().any(|l| l == "mynvshalias"),
        "expected session alias completion, got {cmd_labels:?}"
    );
    assert!(
        cmd_labels.iter().any(|l| l == "mynvshfn"),
        "expected session function completion, got {cmd_labels:?}"
    );

    let var_labels = lsp_complete_labels(&mut h, sid1, "echo $MY_NVSH_TOKEN_").await;
    assert!(
        var_labels.iter().any(|l| l.contains("MY_NVSH_TOKEN_VAR")),
        "expected session env var completion, got {var_labels:?}"
    );

    let path_labels = lsp_complete_labels(&mut h, sid1, "cat alpha_only_").await;
    assert!(
        path_labels.iter().any(|l| l.contains("alpha_only_s1.txt")),
        "expected session1 cwd file completion, got {path_labels:?}"
    );

    let cd_labels = lsp_complete_labels(&mut h, sid1, "cd ").await;
    assert!(
        cd_labels.iter().any(|l| l.contains("sub_only_s1")),
        "expected directory completion for cd, got {cd_labels:?}"
    );
    assert!(
        !cd_labels.iter().any(|l| l.contains("alpha_only_s1.txt")),
        "cd completion should exclude regular files, got {cd_labels:?}"
    );

    // Open a second session in dir2 and confirm completion is isolated per session cwd & env.
    h.input(&format!("<Esc>:NvshNew {}<CR>", dir2.display()))
        .await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.active_session_id.is_some_and(|id| id != sid1)
    })
    .await
    .expect("session 2 created");
    let sid2 = h.current_buf().await;
    h.pump_for(Duration::from_millis(80)).await;

    let s2_paths = lsp_complete_labels(&mut h, sid2, "cat beta_only_").await;
    assert!(
        s2_paths.iter().any(|l| l.contains("beta_only_s2.txt")),
        "expected session2 cwd file completion, got {s2_paths:?}"
    );
    let s2_vars = lsp_complete_labels(&mut h, sid2, "echo $MY_NVSH_TOKEN_").await;
    assert!(
        !s2_vars.iter().any(|l| l.contains("MY_NVSH_TOKEN_VAR")),
        "session1-local env var must not leak into session2 completions: {s2_vars:?}"
    );

    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir1);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[tokio::test]
async fn prompt_lsp_pum_tab_and_cr_confirm_without_submitting_until_confirmed() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Define a unique alias so Tab completion has an unmistakable candidate.
    h.run_command("alias nvsh_unique_pum_cmd='echo PUM_CONFIRMED'").await;

    // Type prefix in Insert mode and press <Tab> to trigger completion popup.
    h.input("nvsh_unique_pum_<Tab>").await;
    let mut saw_pum = false;
    for _ in 0..40 {
        h.pump_for(Duration::from_millis(25)).await;
        if h.eval_lua("return vim.fn.pumvisible()")
            .await
            .as_i64()
            .unwrap_or(0)
            == 1
        {
            saw_pum = true;
            break;
        }
    }
    assert!(saw_pum, "expected <Tab> in Active Prompt to open completion pum");

    // Select first candidate with <Tab>, then press <CR> -> must confirm completion WITHOUT submitting command!
    h.input("<Tab><CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        h.rt.sessions.get(sid).unwrap().lifecycle,
        SessionLifecycle::Idle,
        "<CR> with selected pum item must confirm completion instead of submitting"
    );
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.last().unwrap().contains("nvsh_unique_pum_cmd"),
        "expected confirmed completion text in Active Prompt, got {lines:?}"
    );

    // Second <CR> (with pum closed) must now submit and execute the completed alias!
    h.input("<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.history.entries().last().map(|s| s.as_str()) == Some("nvsh_unique_pum_cmd")
    })
    .await
    .expect("completed alias executed on second <CR>");
    h.pump_for(Duration::from_millis(80)).await;

    let final_lines = h.buf_lines(sid).await;
    assert!(
        final_lines.iter().any(|l| l == "PUM_CONFIRMED"),
        "expected alias output in Session Buffer: {final_lines:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_diagnostics_report_syntax_and_unknown_command_and_clear_on_submit() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Create 1 historical execution first so Active Prompt sits at row 2 (testing +ps line mapping).
    h.run_command("echo diag_history").await;

    async fn wait_diags(
        h: &mut DomainHarness,
        buf: u64,
        expect_non_empty: bool,
    ) -> Vec<(u64, u64, String)> {
        for _ in 0..40 {
            h.pump_for(Duration::from_millis(25)).await;
            let val = h
                .eval_lua(&format!(
                    r#"
                    local out = {{}}
                    for _, d in ipairs(vim.diagnostic.get({buf})) do
                      table.insert(out, {{ d.lnum, d.severity, d.message }})
                    end
                    return out
                    "#
                ))
                .await;
            let arr = val.as_array().unwrap();
            if expect_non_empty != arr.is_empty() {
                return arr
                    .iter()
                    .map(|item| {
                        let a = item.as_array().unwrap();
                        (
                            a[0].as_u64().unwrap(),
                            a[1].as_u64().unwrap(),
                            a[2].as_str().unwrap().to_string(),
                        )
                    })
                    .collect();
            }
        }
        let val = h
            .eval_lua(&format!(
                r#"
                local out = {{}}
                for _, d in ipairs(vim.diagnostic.get({buf})) do
                  table.insert(out, {{ d.lnum, d.severity, d.message }})
                end
                return out
                "#
            ))
            .await;
        val.as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let a = item.as_array().unwrap();
                (
                    a[0].as_u64().unwrap(),
                    a[1].as_u64().unwrap(),
                    a[2].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    // 1. Real syntax error ("echo a ;;") -> Error diagnostic mapped to Active Prompt row 2.
    h.input("echo a ;;").await;
    let syn_diags = wait_diags(&mut h, sid, true).await;
    assert!(
        syn_diags.iter().any(|(lnum, sev, _)| *lnum == 2 && *sev == 1),
        "expected syntax Error diagnostic on Active Prompt row 2, got {syn_diags:?}"
    );

    // 2. Incomplete multi-line input ("echo \"unclosed") -> must NOT produce false syntax error.
    h.input("<Esc>ddiecho \"unclosed").await;
    let incomplete_diags = wait_diags(&mut h, sid, false).await;
    assert!(
        incomplete_diags.is_empty(),
        "incomplete multi-line input must not emit syntax errors: {incomplete_diags:?}"
    );

    // 3. Unknown command: while cursor is still at end of command word, NO warning yet.
    h.input("<Esc>ddidefinitely_unknown_nvsh_cmd_xyz").await;
    h.pump_for(Duration::from_millis(120)).await;
    let typing_diags = wait_diags(&mut h, sid, false).await;
    assert!(
        typing_diags.is_empty(),
        "unknown-command warning must not flash while typing command word: {typing_diags:?}"
    );

    // Once space is typed (moving into argument position), Warning diagnostic appears on row 2!
    h.input(" arg1").await;
    let warn_diags = wait_diags(&mut h, sid, true).await;
    assert!(
        warn_diags
            .iter()
            .any(|(lnum, sev, msg)| *lnum == 2 && *sev == 2 && msg.contains("definitely_unknown_nvsh_cmd_xyz")),
        "expected command-not-found Warning on row 2 after space, got {warn_diags:?}"
    );

    // 4. Submitting clears diagnostics immediately so historical Executions carry ZERO diagnostics!
    h.input("<Esc>ddiecho clean_submit<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("clean submit finished");
    let post_diags = wait_diags(&mut h, sid, false).await;
    assert!(
        post_diags.is_empty(),
        "diagnostics must be cleared after submit and never remain on history: {post_diags:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_hover_shows_unredacted_vars_builtins_aliases_and_ignores_history() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("export MY_API_SECRET_TOKEN=plain_secret_value_42").await;
    h.run_command("alias myhoveralias='echo hover_ok'").await;

    async fn request_hover_md(
        h: &mut DomainHarness,
        buf: u64,
        row0: usize,
        col0: usize,
    ) -> Option<String> {
        let lua = format!(
            r#"
            _G._test_hover_done = false
            _G._test_hover_md = vim.NIL
            local clients = vim.lsp.get_clients({{ bufnr = {buf}, name = "nvsh_lsp" }})
            assert(#clients == 1, "expected nvsh_lsp client attached")
            clients[1]:request("textDocument/hover", {{
              textDocument = {{ uri = vim.uri_from_bufnr({buf}) }},
              position = {{ line = {row0}, character = {col0} }},
            }}, function(err, res)
              if not err and res and res.contents then
                _G._test_hover_md = res.contents.value or vim.NIL
              end
              _G._test_hover_done = true
            end, {buf})
            "#
        );
        h.eval_lua(&lua).await;
        for _ in 0..40 {
            h.pump_for(Duration::from_millis(25)).await;
            if h.eval_lua("return _G._test_hover_done")
                .await
                .as_bool()
                .unwrap_or(false)
            {
                break;
            }
        }
        assert!(
            h.eval_lua("return _G._test_hover_done")
                .await
                .as_bool()
                .unwrap_or(false),
            "timed out waiting for LSP hover"
        );
        h.eval_lua("return _G._test_hover_md")
            .await
            .as_str()
            .map(|s| s.to_string())
    }

    // Hover on historical Command Header (row 0) MUST return None (gated strictly to Active Prompt!).
    let hist_hover = request_hover_md(&mut h, sid, 0, 3).await;
    assert_eq!(
        hist_hover, None,
        "hover on read-only historical Execution must be gated off"
    );

    // Put a command with alias + unredacted secret env var into Active Prompt (last row).
    h.input("myhoveralias $MY_API_SECRET_TOKEN<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    let prompt_row = h.buf_lines(sid).await.len() - 1;

    // Hover on alias at col 2.
    let alias_md = request_hover_md(&mut h, sid, prompt_row, 2)
        .await
        .expect("expected hover on alias");
    assert!(
        alias_md.contains("myhoveralias") && alias_md.contains("echo hover_ok"),
        "expected alias expansion in hover: {alias_md}"
    );

    // Hover on $MY_API_SECRET_TOKEN at col 16 -> Q6: B shows actual unredacted value!
    let var_md = request_hover_md(&mut h, sid, prompt_row, 16)
        .await
        .expect("expected hover on env var");
    assert!(
        var_md.contains("MY_API_SECRET_TOKEN") && var_md.contains("plain_secret_value_42"),
        "expected unredacted variable value in hover (Q6: B): {var_md}"
    );

    // Hover on builtin ("echo") at col 1.
    h.input("ddiecho hi<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    let builtin_md = request_hover_md(&mut h, sid, prompt_row, 1)
        .await
        .expect("expected hover on builtin echo");
    assert!(
        builtin_md.to_lowercase().contains("builtin") && builtin_md.contains("echo"),
        "expected builtin hover for echo: {builtin_md}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_setup_toggles_and_running_state_gates_requests() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Initially attached.
    let count_on = h
        .eval_lua(&format!(
            "return #vim.lsp.get_clients({{ bufnr = {sid}, name = 'nvsh_lsp' }})"
        ))
        .await
        .as_u64()
        .unwrap();
    assert_eq!(count_on, 1);

    // Disable via _G.nvsh.setup({ lsp = { enabled = false } }) -> client stops cleanly.
    h.eval_lua("_G.nvsh.setup({ lsp = { enabled = false } })")
        .await;
    h.pump_for(Duration::from_millis(80)).await;
    let count_off = h
        .eval_lua(&format!(
            "return #vim.lsp.get_clients({{ bufnr = {sid}, name = 'nvsh_lsp' }})"
        ))
        .await
        .as_u64()
        .unwrap();
    assert_eq!(count_off, 0, "setup(lsp.enabled=false) must detach nvsh_lsp");

    // Re-enable with autotrigger=false (for nvim-cmp/blink.cmp users).
    h.eval_lua("_G.nvsh.setup({ lsp = { enabled = true, autotrigger = false } })")
        .await;
    h.pump_for(Duration::from_millis(80)).await;
    let count_re = h
        .eval_lua(&format!(
            "return #vim.lsp.get_clients({{ bufnr = {sid}, name = 'nvsh_lsp' }})"
        ))
        .await
        .as_u64()
        .unwrap();
    assert_eq!(count_re, 1, "setup(lsp.enabled=true) must re-attach nvsh_lsp");

    // While in Running State, LSP requests must be gated off immediately without blocking.
    h.input("sleep 10<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("sleep 10 running");
    h.pump_for(Duration::from_millis(60)).await;

    h.eval_lua(&format!(
        r#"
        _G._test_run_comp_done = false
        _G._test_run_comp_count = -1
        local clients = vim.lsp.get_clients({{ bufnr = {sid}, name = "nvsh_lsp" }})
        clients[1]:request("textDocument/completion", {{
          textDocument = {{ uri = vim.uri_from_bufnr({sid}) }},
          position = {{ line = 0, character = 2 }},
        }}, function(_, res)
          local items = res and (res.items or res) or {{}}
          _G._test_run_comp_count = #items
          _G._test_run_comp_done = true
        end, {sid})
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(100)).await;
    assert!(
        h.eval_lua("return _G._test_run_comp_done")
            .await
            .as_bool()
            .unwrap_or(false),
        "Running State completion request must return immediately without stalling"
    );
    assert_eq!(
        h.eval_lua("return _G._test_run_comp_count")
            .await
            .as_i64()
            .unwrap(),
        0,
        "Running State completion must be gated to empty"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_formatting_indents_active_prompt_and_preserves_heredoc_and_history() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Seed one historical execution so Active Prompt starts at row 2.
    h.run_command("echo keep_unformatted_history").await;

    // 1. Insert unindented multi-line bash block in Active Prompt and run standard vim.lsp.buf.format().
    h.eval_lua(&format!(
        r#"
        local lc = vim.api.nvim_buf_line_count({sid})
        vim.api.nvim_buf_set_lines({sid}, lc - 1, lc, false, {{
          "if true; then",
          "echo from_lsp_format",
          "fi",
        }})
        vim.api.nvim_win_set_cursor(0, {{ lc, 0 }})
        vim.lsp.buf.format({{ bufnr = {sid}, async = true }})
        "#
    ))
    .await;

    for _ in 0..40 {
        h.pump_for(Duration::from_millis(25)).await;
        let lines = h.buf_lines(sid).await;
        if lines.get(3).map(|s| s.as_str()) == Some("  echo from_lsp_format") {
            break;
        }
    }

    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "$ echo keep_unformatted_history",
            "keep_unformatted_history",
            "if true; then",
            "  echo from_lsp_format",
            "fi",
        ],
        "vim.lsp.buf.format() must indent only the Active Prompt via Prompt LSP"
    );

    // 2. Heredoc body lines must NOT be indented by LSP onTypeFormatting.
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("cat <lt><lt>EOF<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("raw_heredoc_line<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("EOF").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["cat <<EOF", "raw_heredoc_line", "EOF"],
        "LSP onTypeFormatting must not indent lines inside a bash heredoc body"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_drops_stale_on_type_formatting_after_changedtick_advances() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // 1. Typing `<M-CR>fi` in one burst after `if true; then` triggers an async onTypeFormatting
    // request for the empty continuation line, then advances changedtick by inserting `fi` at col 0
    // before Rust replies. The stale indent edit must NOT turn `fi` into `  fi`.
    h.input("if true; then").await;
    h.pump_for(Duration::from_millis(80)).await;
    // Send <M-CR>fi directly while Rust is NOT pumping shell/LSP events yet, then flush Neovim's
    // input queue via raw exec_lua so both `<M-CR>` (which dispatches on_type_format at tick T1)
    // and `fi` (which advances changedtick to T2) execute before Rust handles the LSP request.
    h.input("<M-CR>fi").await;
    let pre_reply_lines: Vec<String> = h
        .rt
        .nvim
        .exec_lua(
            &format!("return vim.api.nvim_buf_get_lines({sid}, 0, -1, false)"),
            vec![],
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        pre_reply_lines,
        vec!["if true; then", "fi"],
        "precondition: <M-CR>fi must insert `fi` at col 0 before Rust replies"
    );
    h.pump_for(Duration::from_millis(150)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["if true; then", "fi"],
        "stale onTypeFormatting reply must not indent `fi` typed at col 0 after changedtick advanced"
    );

    // 2. Opening a continuation line via Normal `o` after `if true; then`, then editing line 0
    // before the async onTypeFormatting reply returns, must NOT apply stale indentation to line 1.
    h.input("<Esc>:NvshClear<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("if true; then<Esc>").await;
    h.pump_for(Duration::from_millis(80)).await;
    h.input("o").await;
    h.rt.nvim
        .exec_lua(
            &format!(
                "vim.api.nvim_buf_set_lines({sid}, 0, 2, false, {{ 'echo plain_now', 'next_line' }})"
            ),
            vec![],
        )
        .await
        .unwrap();
    h.pump_for(Duration::from_millis(150)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec!["echo plain_now", "next_line"],
        "stale onTypeFormatting reply must be discarded when earlier prompt lines changed in flight"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_drops_stale_formatting_and_range_formatting_after_changedtick_advances() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // 1. Async textDocument/formatting followed immediately by a buffer edit before Rust replies:
    // the stale formatting edit from tick T1 must NOT double-indent or overwrite tick T2 text.
    h.eval_lua(&format!(
        r#"
        vim.api.nvim_buf_set_lines({sid}, 0, -1, false, {{
          "if true; then",
          "echo stale_fmt",
          "fi",
        }})
        vim.api.nvim_win_set_cursor(0, {{ 1, 0 }})
        vim.lsp.buf.format({{ bufnr = {sid}, async = true }})
        -- User edits buffer while format request is still in flight (changedtick advances).
        vim.api.nvim_buf_set_lines({sid}, 0, -1, false, {{
          "if true; then",
          "  echo already_indented_by_user",
          "fi",
        }})
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(150)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "if true; then",
            "  echo already_indented_by_user",
            "fi",
        ],
        "stale textDocument/formatting reply must not mutate buffer after changedtick advanced"
    );

    // 2. Async textDocument/rangeFormatting followed immediately by a buffer edit before reply:
    // must likewise be discarded when changedtick no longer matches the request snapshot.
    h.eval_lua(&format!(
        r#"
        vim.api.nvim_buf_set_lines({sid}, 0, -1, false, {{
          "if true; then",
          "echo stale_range_fmt",
          "fi",
        }})
        vim.api.nvim_win_set_cursor(0, {{ 2, 0 }})
        vim.lsp.buf.format({{
          bufnr = {sid},
          async = true,
          range = {{ start = {{ 1, 0 }}, ["end"] = {{ 3, 2 }} }},
        }})
        vim.api.nvim_buf_set_lines({sid}, 0, -1, false, {{
          "echo replaced_during_range_format",
          "echo second_line",
          "echo third_line",
        }})
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(150)).await;
    assert_eq!(
        h.buf_lines(sid).await,
        vec![
            "echo replaced_during_range_format",
            "echo second_line",
            "echo third_line",
        ],
        "stale textDocument/rangeFormatting reply must not mutate buffer after changedtick advanced"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn prompt_lsp_semantic_tokens_highlight_active_prompt_and_freeze_on_submit() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // 1. Server advertises semanticTokensProvider.
    let has_provider = h
        .eval_lua(&format!(
            r#"
            local clients = vim.lsp.get_clients({{ bufnr = {sid}, name = "nvsh_lsp" }})
            return #clients == 1 and clients[1].server_capabilities.semanticTokensProvider ~= nil
            "#
        ))
        .await
        .as_bool();
    assert_eq!(has_provider, Some(true), "nvsh_lsp must advertise semanticTokensProvider");

    // 2. Typing a command highlights Active Prompt with live LSP semantic tokens at 10ms debounce.
    let debounce = h
        .eval_lua(&format!(
            r#"
            local st = vim.lsp.semantic_tokens.__STHighlighter
            return st and st.active and st.active[{sid}] and st.active[{sid}].debounce
            "#
        ))
        .await
        .as_u64();
    assert_eq!(debounce, Some(10), "semantic tokens debounce must be 10ms");

    let cmd = r#"if echo "hi $HOME" -n 42; then nope_cmd_xyz; fi # note"#;
    if h.eval_lua("return vim.fn.mode()").await.as_str() != Some("i") {
        h.input("i").await;
    }
    h.input(cmd).await;
    // Pump well under Neovim's default 200ms debounce WITHOUT force_refresh.
    h.pump_for(Duration::from_millis(80)).await;
    let fast_tok = h
        .eval_lua(&format!(
            r#"
            local items = vim.lsp.semantic_tokens.get_at_pos({sid}, 0, 0) or {{}}
            return items[1] and items[1].type or ""
            "#
        ))
        .await;
    assert_eq!(
        fast_tok.as_str(),
        Some("keyword"),
        "expected semantic tokens rendered within 80ms without force_refresh"
    );

    // Move cursor to col 0 (off `nope_cmd_xyz`) and refresh semantic tokens.
    h.input("<Esc>0").await;
    h.eval_lua(&format!(
        r#"vim.lsp.semantic_tokens.force_refresh({sid})"#
    ))
    .await;
    h.pump_for(Duration::from_millis(250)).await;

    let live_groups = h
        .eval_lua(&format!(
            r#"
            local out = {{}}
            for _, col in ipairs({{ 0, 3, 9, 13, 19, 22, 31, 45, 49 }}) do
              local items = vim.lsp.semantic_tokens.get_at_pos({sid}, 0, col) or {{}}
              local tags = {{}}
              for _, it in ipairs(items) do
                table.insert(tags, it.type .. (it.modifiers.unknown and ":unknown" or ""))
              end
              table.insert(out, tostring(col) .. "=" .. table.concat(tags, ","))
            end
            return out
            "#
        ))
        .await;
    let groups: Vec<String> = live_groups
        .as_array()
        .expect("array of token checks")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let has_tag = |needle: &str| groups.iter().any(|g| g.contains(needle));
    assert!(has_tag("0=keyword"), "expected keyword at `if`: {groups:?}");
    assert!(has_tag("3=function"), "expected function at `echo`: {groups:?}");
    assert!(has_tag("9=string"), "expected string at `\"hi `: {groups:?}");
    assert!(has_tag("13=variable"), "expected variable at `$HOME`: {groups:?}");
    assert!(has_tag("19=parameter"), "expected parameter at `-n`: {groups:?}");
    assert!(has_tag("22=number"), "expected number at `42`: {groups:?}");
    assert!(
        has_tag("31=function:unknown"),
        "expected unknown modifier at `nope_cmd_xyz` when cursor is off word: {groups:?}"
    );
    assert!(has_tag("45=keyword"), "expected keyword at `fi`: {groups:?}");
    assert!(has_tag("49=comment"), "expected comment at `# note`: {groups:?}");

    // 3. Moving cursor directly onto `nope_cmd_xyz` clears the `:unknown` modifier on refresh.
    h.eval_lua(&format!(
        r#"
        vim.api.nvim_win_set_cursor(0, {{ 1, 34 }})
        vim.lsp.semantic_tokens.force_refresh({sid})
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(250)).await;
    let while_typing = h
        .eval_lua(&format!(
            r#"
            local items = vim.lsp.semantic_tokens.get_at_pos({sid}, 0, 34) or {{}}
            local it = items[1]
            return it and (it.type .. (it.modifiers.unknown and ":unknown" or "")) or ""
            "#
        ))
        .await;
    assert_eq!(
        while_typing.as_str(),
        Some("function"),
        "cursor on unknown command must suppress :unknown modifier"
    );

    // 4. Refresh off `nope_cmd_xyz`, submit, and verify frozen Command Block retains @lsp.type.* extmarks.
    h.eval_lua(&format!(
        r#"
        vim.api.nvim_win_set_cursor(0, {{ 1, 0 }})
        vim.lsp.semantic_tokens.force_refresh({sid})
        "#
    ))
    .await;
    h.pump_for(Duration::from_millis(250)).await;
    h.input("<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .is_none_or(|s| s.lifecycle == SessionLifecycle::Idle)
    })
    .await
    .expect("submitted command finishes");
    h.pump_for(Duration::from_millis(120)).await;

    let frozen_hls = h
        .eval_lua(&format!(
            r#"
            local ns = vim.api.nvim_get_namespaces().nvsh_ansi
            local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, {{ 0, 0 }}, {{ 0, -1 }}, {{ details = true }})
            local groups = {{}}
            for _, m in ipairs(marks) do
              if m[4] and m[4].hl_group then
                table.insert(groups, m[4].hl_group)
              end
            end
            return groups
            "#
        ))
        .await;
    let hls: Vec<String> = frozen_hls
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(hls.iter().any(|g| g == "@lsp.type.keyword"), "frozen block missing keyword hl: {hls:?}");
    assert!(hls.iter().any(|g| g == "@lsp.type.function"), "frozen block missing function hl: {hls:?}");
    assert!(hls.iter().any(|g| g == "@lsp.type.string"), "frozen block missing string hl: {hls:?}");
    assert!(hls.iter().any(|g| g == "@lsp.type.variable"), "frozen block missing variable hl: {hls:?}");
    assert!(hls.iter().any(|g| g == "@lsp.type.comment"), "frozen block missing comment hl: {hls:?}");
    assert!(
        !hls.iter().any(|g| g == "NvshCommandText"),
        "frozen block with semantic tokens must not fall back to flat NvshCommandText: {hls:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn stale_cached_semantic_tokens_are_not_frozen_after_prompt_changes() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Seed stale cached semantic tokens with `MOD_UNKNOWN` (2) for an older changedtick.
    h.eval_lua(&format!(
        r#"
        local sess = require("nvsh.state").sessions[{sid}]
        local ap_id = sess.active_prompt_id
        local old_tick = vim.api.nvim_buf_get_changedtick({sid}) - 1
        sess.lsp.last_semantic_tokens = {{
          ap_id = ap_id,
          tick = old_tick,
          tokens = {{ {{ 0, 0, 4, 1, 2 }} }},
        }}
        return true
        "#
    ))
    .await;

    h.run_command("echo fresh_ok").await;
    let frozen_hls = h
        .eval_lua(&format!(
            r#"
            local ns = vim.api.nvim_get_namespaces().nvsh_ansi
            local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, {{ 0, 0 }}, {{ 0, -1 }}, {{ details = true }})
            local groups = {{}}
            for _, m in ipairs(marks) do
              if m[4] and m[4].hl_group then
                table.insert(groups, m[4].hl_group)
              end
            end
            return groups
            "#
        ))
        .await;
    let hls: Vec<String> = frozen_hls
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        !hls.iter().any(|g| g == "@lsp.typemod.function.unknown.nvsh"),
        "stale unknown semantic token leaked onto frozen command header: {hls:?}"
    );

    h.shutdown().await;
}
