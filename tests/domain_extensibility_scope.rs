mod common;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};

use common::DomainHarness;
use nvsh::app::AppMode;
use nvsh::types::SessionLifecycle;

#[tokio::test]
async fn all_session_events_fire_with_structured_payloads() {
    let mut h = DomainHarness::start().await;

    // Subscribe to every Session Event defined in GLOSSARY.md via standard Neovim User autocmds.
    h.eval_lua(
        r#"
        _G.nvsh_test_events = {}
        local patterns = {
          "NvshSessionCreated",
          "NvshCommandSubmitted",
          "NvshCommandFinished",
          "NvshCwdChanged",
          "NvshPassthroughEnter",
          "NvshPassthroughLeave",
          "NvshJobBackgrounded",
        }
        local g = vim.api.nvim_create_augroup("NvshEventAudit", { clear = true })
        for _, pat in ipairs(patterns) do
          vim.api.nvim_create_autocmd("User", {
            group = g,
            pattern = pat,
            callback = function(args)
              _G.nvsh_test_events[pat] = (_G.nvsh_test_events[pat] or 0) + 1
              _G.nvsh_test_last = _G.nvsh_test_last or {}
              _G.nvsh_test_last[pat] = args.data
            end,
          })
        end
        "#,
    )
    .await;

    // 1. Trigger NvshSessionCreated via :NvshNew.
    h.input("<Esc>:NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2
    })
    .await
    .expect("Session 2 created");
    h.pump_for(Duration::from_millis(80)).await;
    let s2 = h.current_buf().await;

    // 2. Trigger NvshCommandSubmitted, NvshCwdChanged, NvshCommandFinished.
    h.run_command("cd /tmp && echo evt_ok").await;

    // 3. Trigger NvshJobBackgrounded.
    h.run_command("sleep 0.05 &").await;

    // 4. Trigger NvshPassthroughEnter & NvshPassthroughLeave via Running State `i` + Escape Chord.
    h.input("read _wait<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(s2)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Running)
    })
    .await
    .expect("read running");
    h.pump_for(Duration::from_millis(60)).await;

    h.send_key(KeyCode::Char('i'), KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.mode == AppMode::Passthrough(s2)
    })
    .await
    .expect("entered passthrough");
    h.send_key(KeyCode::Enter, KeyModifiers::NONE).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(s2)
            .is_some_and(|s| s.lifecycle == SessionLifecycle::Idle)
            && rt.mode == AppMode::Nvim
    })
    .await
    .expect("left passthrough");
    h.pump_for(Duration::from_millis(80)).await;

    let audit_ok = h
        .eval_lua(
            r#"
            local e = _G.nvsh_test_events
            local required = {
              "NvshSessionCreated",
              "NvshCommandSubmitted",
              "NvshCommandFinished",
              "NvshCwdChanged",
              "NvshPassthroughEnter",
              "NvshPassthroughLeave",
              "NvshJobBackgrounded",
            }
            for _, pat in ipairs(required) do
              assert((e[pat] or 0) >= 1, "missing Session Event: " .. pat)
            end
            local fin = _G.nvsh_test_last["NvshCommandFinished"]
            assert(type(fin.cmd_id) == "number" and fin.exit_code == 0 and type(fin.duration_ms) == "number")
            return true
            "#,
        )
        .await;
    assert_eq!(audit_ok.as_bool(), Some(true));

    h.shutdown().await;
}

#[tokio::test]
async fn workspace_scope_registers_and_bidirectional_cd_sync() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // Yank Output Block from Session 1 into named Workspace Register "a".
    h.run_command("echo shared_register_payload").await;
    h.input("<Esc>2G\"ayio").await;
    h.pump_for(Duration::from_millis(60)).await;

    // Open Session 2 and verify Workspace Register "a" is shared across sessions.
    h.input(":NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id != Some(s1)
    })
    .await
    .expect("Session 2 created");
    h.pump_for(Duration::from_millis(80)).await;
    let s2 = h.current_buf().await;

    let reg_a = h
        .eval_lua("return vim.fn.getreg('a')")
        .await
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(reg_a, "shared_register_payload\n");

    // Host `:lcd /tmp` in Session 2 must sync Session 2's shell cwd without altering Session 1's cwd.
    h.input("<Esc>:lcd /tmp<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(s2)
            .is_some_and(|s| s.cwd.ends_with("/tmp"))
    })
    .await
    .expect("Host :lcd synced into Session 2 shell cwd");
    h.pump_for(Duration::from_millis(60)).await;

    h.input("i").await;
    h.run_command("pwd").await;
    let s2_lines = h.buf_lines(s2).await;
    assert!(
        s2_lines.iter().any(|l| l.ends_with("/tmp")),
        "Session 2 shell pwd should reflect :lcd /tmp: {s2_lines:?}"
    );

    // Session 1's Session Scope cwd must remain independent of Session 2.
    assert!(
        !h.rt.sessions.get(s1).unwrap().cwd.ends_with("/tmp"),
        "Session 1 cwd must stay isolated from Session 2 :lcd"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn dedicated_nvsh_init_lua_applies_nvsh_config_and_keymaps_before_session_start() {
    let init_file = std::env::temp_dir().join(format!(
        "nvsh_dedicated_init_{}_{}.lua",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(
        &init_file,
        r#"
        _G.nvsh_config = {
          lsp = {
            enabled = false,
            autotrigger = false,
          },
        }
        vim.keymap.set("i", "jk", "<Esc>")
        "#,
    )
    .unwrap();

    let rt = nvsh::app::AppRuntime::start(nvsh::app::AppConfig {
        use_user_nvim: false,
        init_lua_override: Some(init_file.to_string_lossy().into_owned()),
        no_rc: false,
        shell_options: nvsh::shell::posix::ShellInitOptions::default(),
        initial_size: nvsh::types::TermSize { rows: 24, cols: 80 },
        initial_cwd: std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        history_path: None,
    })
    .await
    .expect("start AppRuntime with dedicated init.lua");

    let mut h = DomainHarness { rt };
    h.pump_until(Duration::from_secs(4), |rt| {
        !rt.sessions.is_empty() && rt.active_session_id.is_some()
    })
    .await
    .expect("initial session created");
    h.pump_for(Duration::from_millis(80)).await;

    let sid = h.current_buf().await;
    // Declarative `_G.nvsh_config.lsp.enabled = false` prevented nvsh_lsp from attaching at startup.
    let lsp_count = h
        .eval_lua(&format!(
            "return #vim.lsp.get_clients({{ bufnr = {sid}, name = 'nvsh_lsp' }})"
        ))
        .await
        .as_u64()
        .unwrap();
    assert_eq!(lsp_count, 0, "_G.nvsh_config.lsp.enabled=false must take effect on startup");

    // User keymap `jk` -> `<Esc>` works immediately in Insert Mode.
    h.input("hello").await;
    h.pump_for(Duration::from_millis(40)).await;
    h.input("jk").await;
    h.pump_for(Duration::from_millis(60)).await;
    let mode = h
        .eval_lua("return vim.fn.mode()")
        .await
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(mode, "n", "custom jk keymap from init.lua should exit Insert Mode");

    h.shutdown().await;
    let _ = std::fs::remove_file(&init_file);
}

fn make_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nvsh_ext_rc_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn lua_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

async fn start_with_init(init_file: &std::path::Path, no_rc: bool) -> DomainHarness {
    let rt = nvsh::app::AppRuntime::start(nvsh::app::AppConfig {
        use_user_nvim: false,
        init_lua_override: Some(init_file.to_string_lossy().into_owned()),
        no_rc,
        shell_options: nvsh::shell::posix::ShellInitOptions::default(),
        initial_size: nvsh::types::TermSize { rows: 24, cols: 80 },
        initial_cwd: std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        history_path: None,
    })
    .await
    .expect("start AppRuntime with custom init.lua");

    let mut h = DomainHarness { rt };
    h.pump_until(Duration::from_secs(4), |rt| {
        !rt.sessions.is_empty() && rt.active_session_id.is_some()
    })
    .await
    .expect("initial session created");
    h.pump_for(Duration::from_millis(120)).await;
    h
}

async fn lsp_complete_labels(h: &mut DomainHarness, buf: u64, prompt_text: &str) -> Vec<String> {
    let quoted = lua_quote(prompt_text);
    let setup_lua = format!(
        r#"
        _G._test_rc_comp_done = false
        _G._test_rc_comp_labels = {{}}
        local lc = vim.api.nvim_buf_line_count({buf})
        vim.api.nvim_buf_set_lines({buf}, lc - 1, lc, false, {{ {quoted} }})
        local clients = vim.lsp.get_clients({{ bufnr = {buf}, name = "nvsh_lsp" }})
        assert(#clients == 1, "expected nvsh_lsp client attached")
        local line_text = vim.api.nvim_buf_get_lines({buf}, lc - 1, lc, false)[1] or ""
        clients[1]:request("textDocument/completion", {{
          textDocument = {{ uri = vim.uri_from_bufnr({buf}) }},
          position = {{ line = lc - 1, character = #line_text }},
        }}, function(err, res)
          if not err and res then
            local items = res.items or res
            for _, item in ipairs(items) do
              table.insert(_G._test_rc_comp_labels, item.label)
            end
          end
          _G._test_rc_comp_done = true
        end, {buf})
        "#
    );
    h.eval_lua(&setup_lua).await;
    for _ in 0..40 {
        h.pump_for(Duration::from_millis(25)).await;
        if h.eval_lua("return _G._test_rc_comp_done")
            .await
            .as_bool()
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(
        h.eval_lua("return _G._test_rc_comp_done")
            .await
            .as_bool()
            .unwrap_or(false),
        "timed out waiting for LSP completion on {prompt_text:?}"
    );
    h.eval_lua("return _G._test_rc_comp_labels")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

async fn lsp_hover_md(
    h: &mut DomainHarness,
    buf: u64,
    row0: usize,
    col0: usize,
) -> Option<String> {
    let lua = format!(
        r#"
        _G._test_rc_hover_done = false
        _G._test_rc_hover_md = vim.NIL
        local clients = vim.lsp.get_clients({{ bufnr = {buf}, name = "nvsh_lsp" }})
        assert(#clients == 1, "expected nvsh_lsp client attached")
        clients[1]:request("textDocument/hover", {{
          textDocument = {{ uri = vim.uri_from_bufnr({buf}) }},
          position = {{ line = {row0}, character = {col0} }},
        }}, function(err, res)
          if not err and res and res.contents then
            _G._test_rc_hover_md = res.contents.value or vim.NIL
          end
          _G._test_rc_hover_done = true
        end, {buf})
        "#
    );
    h.eval_lua(&lua).await;
    for _ in 0..40 {
        h.pump_for(Duration::from_millis(25)).await;
        if h.eval_lua("return _G._test_rc_hover_done")
            .await
            .as_bool()
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(
        h.eval_lua("return _G._test_rc_hover_done")
            .await
            .as_bool()
            .unwrap_or(false),
        "timed out waiting for LSP hover"
    );
    h.eval_lua("return _G._test_rc_hover_md")
        .await
        .as_str()
        .map(|s| s.to_string())
}

#[tokio::test]
async fn rc_autoload_loads_env_aliases_and_surfaces_in_prompt_lsp() {
    let dir = make_temp_dir("silent_lsp");
    let rc_file = dir.join("silent_rc.sh");
    let init_file = dir.join("init.lua");

    std::fs::write(
        &rc_file,
        "export NVSH_AUTOLOAD_VAR=rc_secret_99\n\
         alias nvsh_rc_greet='echo hello_from_rc_alias'\n\
         nvsh_rc_helper() { echo \"helper:$1\"; }\n",
    )
    .unwrap();
    std::fs::write(
        &init_file,
        format!(
            "_G.nvsh_config = {{\n  shell = {{ rc = {} }},\n}}\n",
            lua_quote(&rc_file.to_string_lossy())
        ),
    )
    .unwrap();

    let mut h = start_with_init(&init_file, false).await;
    let sid = h.current_buf().await;

    // Silent RC leaves a completely clean prompt with zero startup Execution blocks.
    assert_eq!(h.buf_lines(sid).await, vec![""]);
    let exec_count = h
        .eval_lua(&format!("return #_G.nvsh.get_executions({sid})"))
        .await
        .as_u64()
        .unwrap();
    assert_eq!(exec_count, 0, "silent RC must not insert extra startup blocks");

    // Env var, alias, and function are immediately usable in the first command.
    h.run_command(
        "nvsh_rc_greet && printf '%s|%s\\n' \"$NVSH_AUTOLOAD_VAR\" \"$(nvsh_rc_helper ok)\"",
    )
    .await;
    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "hello_from_rc_alias"),
        "expected RC alias output in {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "rc_secret_99|helper:ok"),
        "expected RC env var and function output in {lines:?}"
    );

    // RC-loaded alias, function, and env var surface in Prompt LSP completion and hover.
    let cmd_labels = lsp_complete_labels(&mut h, sid, "nvsh_rc_").await;
    assert!(
        cmd_labels.iter().any(|l| l == "nvsh_rc_greet"),
        "expected RC alias in LSP completions: {cmd_labels:?}"
    );
    assert!(
        cmd_labels.iter().any(|l| l == "nvsh_rc_helper"),
        "expected RC function in LSP completions: {cmd_labels:?}"
    );

    let var_labels = lsp_complete_labels(&mut h, sid, "echo $NVSH_AUTOLOAD_").await;
    assert!(
        var_labels.iter().any(|l| l.contains("NVSH_AUTOLOAD_VAR")),
        "expected RC env var in LSP completions: {var_labels:?}"
    );

    h.input("<Esc>ddinvsh_rc_greet $NVSH_AUTOLOAD_VAR<Esc>").await;
    h.pump_for(Duration::from_millis(60)).await;
    let prompt_row = h.buf_lines(sid).await.len() - 1;

    let alias_hover = lsp_hover_md(&mut h, sid, prompt_row, 2)
        .await
        .expect("expected hover for RC alias");
    assert!(
        alias_hover.contains("nvsh_rc_greet") && alias_hover.contains("echo hello_from_rc_alias"),
        "expected alias expansion in hover: {alias_hover}"
    );

    let var_hover = lsp_hover_md(&mut h, sid, prompt_row, 18)
        .await
        .expect("expected hover for RC env var");
    assert!(
        var_hover.contains("NVSH_AUTOLOAD_VAR") && var_hover.contains("rc_secret_99"),
        "expected env var value in hover: {var_hover}"
    );

    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rc_autoload_displays_output_in_folded_startup_block_and_respects_no_rc() {
    let dir = make_temp_dir("folded_and_no_rc");
    let rc1 = dir.join("01_first.sh");
    let rc2 = dir.join("02_second.sh");
    let missing_rc = dir.join("does_not_exist.sh");
    let init_list = dir.join("init_list.lua");
    let init_missing = dir.join("init_missing.lua");

    std::fs::write(
        &rc1,
        "export NVSH_RC_ORDER=\"one\"\n\
         printf '\\033[36mrc_first_line\\033[0m\\n'\n",
    )
    .unwrap();
    std::fs::write(
        &rc2,
        "export NVSH_RC_ORDER=\"${NVSH_RC_ORDER}:two\"\n\
         echo \"rc_second_line\"\n\
         echo \"rc_err_line\" >&2\n",
    )
    .unwrap();

    let rc1_q = lua_quote(&rc1.to_string_lossy());
    let rc2_q = lua_quote(&rc2.to_string_lossy());
    let missing_q = lua_quote(&missing_rc.to_string_lossy());

    std::fs::write(
        &init_list,
        format!("_G.nvsh_config = {{\n  shell = {{ rc = {{ {rc1_q}, {rc2_q} }} }},\n}}\n"),
    )
    .unwrap();
    std::fs::write(
        &init_missing,
        format!("_G.nvsh_config = {{\n  shell = {{ rc = {missing_q} }},\n}}\n"),
    )
    .unwrap();

    // 1. Multi-file RC list loads in order and displays output in a folded-closed read-only block
    // strictly above the writable Active Prompt (focused in Insert Mode).
    {
        let mut h = start_with_init(&init_list, false).await;
        let sid = h.current_buf().await;

        let lines = h.buf_lines(sid).await;
        assert_eq!(lines.len(), 5, "expected header + 3 output lines + prompt: {lines:?}");
        assert!(
            lines[0].starts_with("$ source ")
                && lines[0].contains("01_first.sh")
                && lines[0].contains("02_second.sh"),
            "unexpected startup header: {:?}",
            lines[0]
        );
        assert_eq!(&lines[1..5], &["rc_first_line", "rc_second_line", "rc_err_line", ""]);

        let state = h
            .eval_lua(&format!(
                r#"
                local execs = _G.nvsh.get_executions({sid})
                local ns = vim.api.nvim_get_namespaces().nvsh_prompt_prefix
                local marks = vim.api.nvim_buf_get_extmarks({sid}, ns, 0, -1, {{}})
                return {{
                  foldclosed = vim.fn.foldclosed(1),
                  foldclosedend = vim.fn.foldclosedend(1),
                  mode = vim.fn.mode(),
                  cursor = vim.api.nvim_win_get_cursor(0),
                  exec_count = #execs,
                  exec_status = execs[1] and execs[1].status or "",
                  exec_exit = execs[1] and execs[1].exit_code or -1,
                  prompt_prefix_row = #marks == 1 and marks[1][2] or -1,
                }}
                "#
            ))
            .await;
        let m = state.as_map().unwrap();
        let get_i64 = |key: &str| {
            m.iter()
                .find(|(k, _)| k.as_str() == Some(key))
                .and_then(|(_, v)| v.as_i64())
        };
        let get_str = |key: &str| {
            m.iter()
                .find(|(k, _)| k.as_str() == Some(key))
                .and_then(|(_, v)| v.as_str())
        };
        let cursor = m
            .iter()
            .find(|(k, _)| k.as_str() == Some("cursor"))
            .and_then(|(_, v)| v.as_array())
            .unwrap();
        assert_eq!(get_i64("foldclosed"), Some(1), "startup RC block must be folded closed");
        assert_eq!(get_i64("foldclosedend"), Some(4));
        assert_eq!(get_str("mode"), Some("i"), "cursor must stay in Insert Mode on Active Prompt");
        assert_eq!(cursor[0].as_i64(), Some(5));
        assert_eq!(get_i64("exec_count"), Some(1));
        assert_eq!(get_str("exec_status"), Some("finished"));
        assert_eq!(get_i64("exec_exit"), Some(0));
        assert_eq!(get_i64("prompt_prefix_row"), Some(4));

        // Startup Execution block is read-only; Active Prompt stays writable and runs commands below it.
        h.input("<Esc>1Gdd2Gdd").await;
        h.pump_for(Duration::from_millis(60)).await;
        assert_eq!(h.buf_lines(sid).await, lines, "startup RC block must remain immutable");

        h.input("Gi").await;
        h.pump_for(Duration::from_millis(40)).await;
        h.run_command("printf '%s\\n' \"$NVSH_RC_ORDER\"").await;
        let after = h.buf_lines(sid).await;
        assert!(
            after.iter().any(|l| l == "one:two"),
            "multi-file RC list must execute in order: {after:?}"
        );

        h.shutdown().await;
    }

    // 2. `--no-rc` (`no_rc: true`) skips RC loading completely despite init.lua config.
    {
        let mut h = start_with_init(&init_list, true).await;
        let sid = h.current_buf().await;

        assert_eq!(h.buf_lines(sid).await, vec![""], "no_rc must leave buffer clean");
        let exec_count = h
            .eval_lua(&format!("return #_G.nvsh.get_executions({sid})"))
            .await
            .as_u64()
            .unwrap();
        assert_eq!(exec_count, 0);

        h.run_command("printf 'ORDER=%s\\n' \"${NVSH_RC_ORDER:-unset}\"").await;
        let lines = h.buf_lines(sid).await;
        assert!(
            lines.iter().any(|l| l == "ORDER=unset"),
            "no_rc must prevent sourcing configured RC files: {lines:?}"
        );

        h.shutdown().await;
    }

    // 3. Missing explicit RC file shows warning block folded at startup without blocking startup.
    {
        let mut h = start_with_init(&init_missing, false).await;
        let sid = h.current_buf().await;

        let lines = h.buf_lines(sid).await;
        assert_eq!(lines.len(), 3, "expected header + warning + prompt: {lines:?}");
        assert!(
            lines[0].starts_with("$ source ") && lines[0].contains("does_not_exist.sh"),
            "unexpected missing RC header: {:?}",
            lines[0]
        );
        assert!(
            lines[1].contains("does_not_exist.sh") && lines[1].contains("No such file or directory"),
            "expected missing RC warning line: {:?}",
            lines[1]
        );
        assert_eq!(lines[2], "");
        assert_eq!(
            h.eval_lua("return vim.fn.foldclosed(1)").await.as_i64(),
            Some(1),
            "missing RC warning block must be folded closed"
        );

        h.run_command("echo after_missing_rc").await;
        let after = h.buf_lines(sid).await;
        assert!(
            after.iter().any(|l| l == "after_missing_rc"),
            "session must stay interactive after missing explicit RC warning: {after:?}"
        );

        h.shutdown().await;
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn statusline_config_false_lets_user_or_plugin_own_statusline() {
    let dir = make_temp_dir("statusline_override");
    let init_file = dir.join("init.lua");
    std::fs::write(
        &init_file,
        r#"
        _G.nvsh_config = {
          statusline = false,
        }
        vim.o.statusline = "CUSTOM_STL"
        "#,
    )
    .unwrap();

    let mut h = start_with_init(&init_file, true).await;
    let stl = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].statusline")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        !stl.contains("nvsh_statusline"),
        "expected statusline=false to stop overwriting window statusline, got: {stl:?}"
    );
    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_neovim_options_highlights_and_file_window_isolation() {
    let dir = make_temp_dir("native_nvim_opts");
    let init_file = dir.join("init.lua");
    let sample_file = dir.join("sample.txt");
    std::fs::write(&sample_file, "hello file\n").unwrap();
    std::fs::write(
        &init_file,
        r##"
        vim.o.number = true
        vim.o.signcolumn = "yes"
        vim.o.statusline = "USER_GLOBAL_STL"
        vim.o.completeopt = "menuone,fuzzy"
        vim.api.nvim_set_hl(0, "NvshPromptPrefix", { fg = "#ff00ff", bold = true })
        vim.api.nvim_create_autocmd("FileType", {
          pattern = "nvsh",
          callback = function()
            vim.wo.wrap = false
          end,
        })
        "##,
    )
    .unwrap();

    let mut h = start_with_init(&init_file, true).await;

    // 1. Default highlights respect user overrides.
    let prefix_fg = h
        .eval_lua("return vim.api.nvim_get_hl(0, { name = 'NvshPromptPrefix' }).fg")
        .await
        .as_u64();
    assert_eq!(prefix_fg, Some(0xff00ff), "NvshPromptPrefix must keep user color");

    // 2. Global statusline, completeopt, and FileType nvsh overrides are respected.
    let win_stl = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].statusline")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        !win_stl.contains("nvsh_statusline"),
        "window statusline must not override user global statusline: {win_stl:?}"
    );

    let bo_co = h
        .eval_lua("return vim.bo.completeopt")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    let eff_co = h
        .eval_lua("return vim.o.completeopt")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(bo_co, "", "completeopt must not inject a buffer-local override");
    assert_eq!(eff_co, "menuone,fuzzy", "completeopt must preserve user global setting");

    let wrap_in_session = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].wrap")
        .await
        .as_bool();
    assert_eq!(
        wrap_in_session,
        Some(false),
        "FileType nvsh autocmd must override default wrap=true"
    );

    // 3. Opening a real file in the same window restores original window options.
    h.input(&format!("<Esc>:edit {}<CR>", sample_file.display()))
        .await;
    h.pump_for(Duration::from_millis(100)).await;

    let file_num = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].number")
        .await
        .as_bool();
    let file_sign = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].signcolumn")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    let file_foldexpr = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].foldexpr")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    let file_stl = h
        .eval_lua("return vim.wo[vim.api.nvim_get_current_win()].statusline")
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(file_num, Some(true), "file window must restore number=true");
    assert_eq!(file_sign, "yes", "file window must restore signcolumn=yes");
    assert!(
        !file_foldexpr.contains("nvsh_foldexpr"),
        "file window must not inherit nvsh_foldexpr: {file_foldexpr:?}"
    );
    assert!(
        !file_stl.contains("nvsh_statusline"),
        "file window must not inherit nvsh_statusline: {file_stl:?}"
    );

    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn public_lua_api_history_prompt_and_submit() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    h.run_command("echo alpha_hist").await;
    h.run_command("echo beta_hist").await;

    // Call get_history via vim.schedule so AppRuntime can service the rpcrequest while pumping.
    h.eval_lua(
        r#"
        _G._test_hist_done = false
        _G._test_hist = nil
        vim.schedule(function()
          _G._test_hist = _G.nvsh.get_history()
          _G._test_hist_done = true
        end)
        "#,
    )
    .await;
    for _ in 0..40 {
        h.pump_for(Duration::from_millis(25)).await;
        if h.eval_lua("return _G._test_hist_done")
            .await
            .as_bool()
            .unwrap_or(false)
        {
            break;
        }
    }
    assert!(
        h.eval_lua("return _G._test_hist_done")
            .await
            .as_bool()
            .unwrap_or(false),
        "timed out waiting for _G.nvsh.get_history()"
    );
    let hist = h.eval_lua("return _G._test_hist").await;
    let entries: Vec<String> = hist
        .as_array()
        .expect("history must be an array")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let alpha_pos = entries
        .iter()
        .position(|e| e == "echo alpha_hist")
        .expect("alpha_hist missing from _G.nvsh.get_history()");
    let beta_pos = entries
        .iter()
        .position(|e| e == "echo beta_hist")
        .expect("beta_hist missing from _G.nvsh.get_history()");
    assert!(
        alpha_pos < beta_pos,
        "expected history order alpha < beta, got {entries:?}"
    );

    // set_prompt replaces Active Prompt text.
    let set_ok = h
        .eval_lua(r#"return _G.nvsh.set_prompt("echo hello ")"#)
        .await
        .as_bool();
    assert_eq!(set_ok, Some(true));
    let lines = h.buf_lines(sid).await;
    assert_eq!(lines.last().map(String::as_str), Some("echo hello "));

    // insert_prompt inserts mid-line at explicit 1-based row and 0-based col.
    let prompt_row1 = lines.len();
    let ins_ok = h
        .eval_lua(&format!(
            r#"return _G.nvsh.insert_prompt("world", {{ row = {prompt_row1}, col = 5 }})"#,
        ))
        .await
        .as_bool();
    assert_eq!(ins_ok, Some(true));
    let lines = h.buf_lines(sid).await;
    assert_eq!(lines.last().map(String::as_str), Some("echo worldhello "));

    // submit stashes non-empty prompt draft, executes command, and restores draft.
    assert_eq!(
        h.eval_lua(r#"return _G.nvsh.set_prompt("draft_keep")"#)
            .await
            .as_bool(),
        Some(true)
    );
    assert_eq!(
        h.eval_lua(r#"return _G.nvsh.submit("echo submitted_via_api")"#)
            .await
            .as_bool(),
        Some(true)
    );
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(sid)
            .map(|s| s.lifecycle == SessionLifecycle::Idle)
            .unwrap_or(false)
    })
    .await
    .expect("submitted command should finish");
    h.pump_for(Duration::from_millis(80)).await;

    let lines = h.buf_lines(sid).await;
    assert!(
        lines.iter().any(|l| l == "submitted_via_api"),
        "expected submitted command output in {lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("draft_keep"),
        "expected stashed draft restored into Active Prompt: {lines:?}"
    );

    // Non-session scratch buffer must be rejected safely.
    let non_session_results = h
        .eval_lua(
            r#"
            local scratch = vim.api.nvim_create_buf(false, true)
            vim.api.nvim_set_current_buf(scratch)
            local r1 = _G.nvsh.set_prompt("nope")
            local r2 = _G.nvsh.insert_prompt("nope")
            local r3 = _G.nvsh.submit("echo nope")
            return { r1, r2, r3 }
            "#,
        )
        .await;
    let bools: Vec<bool> = non_session_results
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_bool().unwrap())
        .collect();
    assert_eq!(bools, vec![false, false, false]);

    h.shutdown().await;
}
