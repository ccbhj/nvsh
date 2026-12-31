mod common;

use std::time::Duration;

use common::DomainHarness;

#[tokio::test]
async fn multi_session_buffers_isolate_cwd_and_env() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    h.run_command("export SESSION_TAG=from_s1 && cd /tmp && pwd")
        .await;
    let s1_lines = h.buf_lines(s1).await;
    assert!(
        s1_lines.iter().any(|l| l.ends_with("/tmp")),
        "Session 1 should be in /tmp: {s1_lines:?}"
    );

    // Create a second independent Session Buffer via :NvshNew.
    h.input("<Esc>:NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id != Some(s1)
    })
    .await
    .expect("Session 2 created");
    h.pump_for(Duration::from_millis(60)).await;

    let s2 = h.current_buf().await;
    assert_ne!(s1, s2);

    // Session 2 must NOT inherit Session 1's env or cwd mutation.
    h.run_command("echo \"TAG=${SESSION_TAG:-unset}\" && pwd")
        .await;
    let s2_lines = h.buf_lines(s2).await;
    assert!(
        s2_lines.iter().any(|l| l == "TAG=unset"),
        "Session 2 must isolate env from Session 1: {s2_lines:?}"
    );
    assert!(
        !s2_lines.iter().any(|l| l == "/tmp" || l == "/private/tmp"),
        "Session 2 must isolate cwd from Session 1: {s2_lines:?}"
    );

    h.shutdown().await;
}

fn make_unique_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nvsh_ws_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

#[tokio::test]
async fn splits_from_session_buffer_spawn_independent_sessions_inheriting_cwd() {
    let dir = make_unique_temp_dir("split_cwd");
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    h.run_command(&format!(
        "export SPLIT_SECRET=only_in_s1 && cd '{}' && echo s1_origin",
        dir.display()
    ))
    .await;

    for (label, keys) in [
        (":vsplit", "<Esc>:vsplit<CR>"),
        (":split", "<Esc>:split<CR>"),
        ("<C-w>v", "<Esc><C-w>v"),
        ("<C-w>s", "<Esc><C-w>s"),
    ] {
        h.input(keys).await;
        h.pump_until(Duration::from_secs(3), |rt| {
            rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
        })
        .await
        .unwrap_or_else(|e| panic!("{label} should create a fresh Session Buffer: {e}"));
        h.pump_for(Duration::from_millis(80)).await;

        let s2 = h.current_buf().await;
        assert_ne!(s1, s2, "{label} must not mirror Session 1");

        // The two non-floating windows must display distinct buffers (no mirroring).
        let distinct = h
            .eval_lua(
                r#"
                local wins = vim.api.nvim_list_wins()
                assert(#wins == 2, "expected 2 windows, got " .. #wins)
                return vim.api.nvim_win_get_buf(wins[1]) ~= vim.api.nvim_win_get_buf(wins[2])
                "#,
            )
            .await
            .as_bool()
            .unwrap();
        assert!(distinct, "{label} must display distinct Session Buffers in the two windows");

        // New Session Buffer inherits Session 1's cwd while isolating env and history.
        h.run_command("echo \"ENV=${SPLIT_SECRET:-unset}\" && pwd -P")
            .await;
        let s2_lines = h.buf_lines(s2).await;
        assert!(
            s2_lines.iter().any(|l| l == "ENV=unset"),
            "{label} must isolate env from Session 1: {s2_lines:?}"
        );
        assert!(
            s2_lines.iter().any(|l| l == &dir.display().to_string()),
            "{label} must inherit Session 1 cwd ({}): {s2_lines:?}",
            dir.display()
        );
        assert!(
            !s2_lines.iter().any(|l| l == "s1_origin"),
            "{label} must have independent Execution history: {s2_lines:?}"
        );

        // Close split window -> destroys s2 and focuses s1 again.
        h.input("<Esc>:q<CR>").await;
        h.pump_until(Duration::from_secs(3), |rt| {
            rt.sessions.session_ids().len() == 1
                && rt.sessions.get(s2).is_none()
                && rt.active_session_id == Some(s1)
        })
        .await
        .unwrap_or_else(|e| panic!("closing {label} split must destroy new session: {e}"));
        h.pump_for(Duration::from_millis(60)).await;
    }

    let _ = std::fs::remove_dir_all(&dir);
    h.shutdown().await;
}

#[tokio::test]
async fn blank_new_splits_and_tabs_from_session_buffer_spawn_sessions_inheriting_cwd() {
    let dir = make_unique_temp_dir("blank_splits");
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    h.run_command(&format!("cd '{}'", dir.display())).await;

    for (label, open_keys, close_keys, expect_tabs) in [
        (":vnew", "<Esc>:vnew<CR>", "<Esc>:q<CR>", 1u64),
        (":new", "<Esc>:new<CR>", "<Esc>:q<CR>", 1u64),
        (":tab split", "<Esc>:tab split<CR>", "<Esc>:tabclose<CR>", 2u64),
        (":tabnew", "<Esc>:tabnew<CR>", "<Esc>:tabclose<CR>", 2u64),
    ] {
        h.input(open_keys).await;
        h.pump_until(Duration::from_secs(3), |rt| {
            rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
        })
        .await
        .unwrap_or_else(|e| panic!("{label} should create a fresh Session Buffer: {e}"));
        h.pump_for(Duration::from_millis(80)).await;

        let s2 = h.current_buf().await;
        assert_ne!(s1, s2, "{label} must create a distinct Session Buffer");

        let tab_count = h
            .eval_lua("return #vim.api.nvim_list_tabpages()")
            .await
            .as_u64()
            .unwrap();
        assert_eq!(tab_count, expect_tabs, "{label} tab count mismatch");

        // No throwaway unnamed buffer may linger in the buffer list.
        let unnamed_count = h
            .eval_lua(
                r#"
                local n = 0
                for _, b in ipairs(vim.api.nvim_list_bufs()) do
                  if vim.api.nvim_buf_is_valid(b) and vim.bo[b].buflisted and vim.api.nvim_buf_get_name(b) == "" then
                    n = n + 1
                  end
                end
                return n
                "#,
            )
            .await
            .as_u64()
            .unwrap();
        assert_eq!(unnamed_count, 0, "{label} must not leave a throwaway unnamed buffer in :ls");

        h.run_command("pwd -P").await;
        let s2_lines = h.buf_lines(s2).await;
        assert!(
            s2_lines.iter().any(|l| l == &dir.display().to_string()),
            "{label} must inherit Session 1 cwd ({}): {s2_lines:?}",
            dir.display()
        );

        h.input(close_keys).await;
        h.pump_until(Duration::from_secs(3), |rt| {
            rt.sessions.session_ids().len() == 1
                && rt.sessions.get(s2).is_none()
                && rt.active_session_id == Some(s1)
        })
        .await
        .unwrap_or_else(|e| panic!("closing {label} must destroy new session and refocus s1: {e}"));
        h.pump_for(Duration::from_millis(60)).await;
    }

    let _ = std::fs::remove_dir_all(&dir);
    h.shutdown().await;
}

#[tokio::test]
async fn file_splits_and_splits_from_file_buffer_keep_standard_vim_behavior() {
    let dir = make_unique_temp_dir("file_splits");
    let note_file = dir.join("note.txt");
    std::fs::write(&note_file, "file_split_body\n").unwrap();

    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // 1. :vsplit <file> from Session Buffer opens the File Buffer without spawning a Session Buffer.
    h.input(&format!("<Esc>:vsplit {}<CR>", note_file.display()))
        .await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect(":vsplit <file> focused File Buffer");
    h.pump_for(Duration::from_millis(120)).await;

    let file_buf = h.current_buf().await;
    assert_ne!(file_buf, s1);
    assert_eq!(h.current_lines().await, vec!["file_split_body"]);
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        1,
        ":vsplit <file> must not create a spurious Session Buffer"
    );

    // 2. Splitting while focused in a File Buffer keeps standard Vim behavior (shares File Buffer, no new Session Buffer).
    h.input(":vsplit<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(h.current_buf().await, file_buf);
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        1,
        ":vsplit from File Buffer must not create a Session Buffer"
    );

    // 3. :vnew (no file) while focused in a File Buffer opens a regular blank buffer, NOT a Session Buffer.
    h.input(":vnew<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        1,
        ":vnew from File Buffer must not create a Session Buffer"
    );

    // Close all three File Buffer windows -> back to Session 1 alive and active.
    h.input(":q<CR>:q<CR>:q<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.active_session_id == Some(s1)
    })
    .await
    .expect("closing file splits returns focus to Session 1");
    h.pump_for(Duration::from_millis(60)).await;

    // 4. :vnew <file> and :tabnew <file> from Session Buffer also open the file without spawning sessions.
    h.input(&format!(":vnew {}<CR>", note_file.display())).await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect(":vnew <file> focused File Buffer");
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(h.rt.sessions.session_ids().len(), 1);
    h.input(":q<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.active_session_id == Some(s1)
    })
    .await
    .expect("returned to s1 after :vnew <file> closed");

    h.input(&format!(":tabnew {}<CR>", note_file.display()))
        .await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect(":tabnew <file> focused File Buffer");
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(h.rt.sessions.session_ids().len(), 1);
    h.input(":tabclose<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.active_session_id == Some(s1)
    })
    .await
    .expect("returned to s1 after :tabnew <file> closed");

    let _ = std::fs::remove_dir_all(&dir);
    h.shutdown().await;
}

#[tokio::test]
async fn closing_session_window_destroys_session_while_inplace_switch_preserves_it() {
    let dir = make_unique_temp_dir("win_close_lifecycle");
    let sample_file = dir.join("stay_hidden.txt");
    std::fs::write(&sample_file, "inplace_file_line\n").unwrap();

    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // Create s2 and s3 in splits.
    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("s2 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s2 = h.current_buf().await;

    h.input("<Esc>:split<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 3
            && rt
                .active_session_id
                .is_some_and(|id| id != s1 && id != s2)
    })
    .await
    .expect("s3 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s3 = h.current_buf().await;

    // 1. :q on s3 destroys s3 and removes its buffer (no zombie in :ls).
    h.input("<Esc>:q<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.get(s3).is_none()
            && rt.sessions.get(s1).is_some()
            && rt.sessions.get(s2).is_some()
            && rt.active_session_id == Some(s2)
    })
    .await
    .expect(":q destroyed s3 and focused s2");
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua(&format!("return vim.api.nvim_buf_is_valid({s3})"))
            .await
            .as_bool(),
        Some(false),
        "closed session buffer s3 must be deleted from Neovim buffer list"
    );

    // 2. <C-w>c on s2 destroys s2 and focuses s1 cleanly.
    h.input("<Esc><C-w>c").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.get(s2).is_none()
            && rt.sessions.get(s1).is_some()
            && rt.active_session_id == Some(s1)
    })
    .await
    .expect("<C-w>c destroyed s2 and focused s1");
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua(&format!("return vim.api.nvim_buf_is_valid({s2})"))
            .await
            .as_bool(),
        Some(false)
    );

    // 3. :only from a new split s4 destroys s1 while keeping s4 alive and active.
    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("s4 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s4 = h.current_buf().await;

    h.input("<Esc>:only<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.get(s1).is_none()
            && rt.sessions.get(s4).is_some()
            && rt.active_session_id == Some(s4)
    })
    .await
    .expect(":only destroyed s1 while keeping s4 active");
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua(&format!("return vim.api.nvim_buf_is_valid({s1})"))
            .await
            .as_bool(),
        Some(false)
    );

    // 4. Switching buffers in-place with :e <file> keeps s4 alive hidden; :b# switches back.
    h.input("i").await;
    h.run_command("export INPLACE_KEEP=yes").await;
    h.input(&format!("<Esc>:e {}<CR>", sample_file.display()))
        .await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect(":e switched window to File Buffer");
    h.pump_for(Duration::from_millis(80)).await;
    assert!(
        h.rt.sessions.get(s4).is_some(),
        "in-window :e must preserve Session Buffer alive in background"
    );

    h.input(":b#<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.active_session_id == Some(s4)
    })
    .await
    .expect(":b# returned to hidden Session Buffer s4");
    h.pump_for(Duration::from_millis(60)).await;

    h.input("i").await;
    h.run_command("echo KEEP=$INPLACE_KEEP").await;
    assert!(
        h.buf_lines(s4).await.iter().any(|l| l == "KEEP=yes"),
        "hidden Session Buffer must keep its shell state across :e and :b#"
    );

    // 5. Closing the last remaining window quits nvsh cleanly.
    h.input("<Esc>:q<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| rt.should_quit)
        .await
        .expect(":q on the last window must quit nvsh cleanly");

    let _ = std::fs::remove_dir_all(&dir);
    h.shutdown().await;
}

#[tokio::test]
async fn tabclose_destroys_all_tab_sessions_running_split_close_kills_job_and_break_pane_moves_intact() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // 1. Open Tab 2 with two split Session Buffers (s2, s3), then :tabclose -> both destroyed, s1 refocused.
    h.input("<Esc>:tabnew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("Tab 2 session s2 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s2 = h.current_buf().await;

    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 3
            && rt
                .active_session_id
                .is_some_and(|id| id != s1 && id != s2)
    })
    .await
    .expect("Tab 2 split session s3 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s3 = h.current_buf().await;

    h.input("<Esc>:tabclose<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 1
            && rt.sessions.get(s2).is_none()
            && rt.sessions.get(s3).is_none()
            && rt.active_session_id == Some(s1)
    })
    .await
    .expect(":tabclose must destroy all Session Buffers in closed tab and refocus s1");
    h.pump_for(Duration::from_millis(60)).await;
    assert_eq!(
        h.eval_lua(&format!(
            "return vim.api.nvim_buf_is_valid({s2}) or vim.api.nvim_buf_is_valid({s3})"
        ))
        .await
        .as_bool(),
        Some(false),
        "buffers for sessions destroyed by :tabclose must be deleted"
    );

    // 2. Closing a split running a foreground command (`sleep 30`) destroys that session cleanly.
    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("running split s4 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s4 = h.current_buf().await;

    h.input("sleep 30<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions
            .get(s4)
            .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Running)
    })
    .await
    .expect("s4 entered Running state");
    h.pump_for(Duration::from_millis(60)).await;

    h.input("<Esc>:q<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.get(s4).is_none()
            && rt.sessions.get(s1).is_some()
            && rt.active_session_id == Some(s1)
    })
    .await
    .expect("closing a running session split must destroy it and refocus s1");
    h.pump_for(Duration::from_millis(60)).await;

    // 3. <C-w>T breaks a split Session Buffer out into its own Tab intact (no destruction, no duplicate).
    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("s5 created for break-pane");
    h.pump_for(Duration::from_millis(60)).await;
    let s5 = h.current_buf().await;
    h.run_command("export BREAK_PANE_TAG=intact_s5").await;

    h.input("<Esc><C-w>T").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        h.eval_lua("return #vim.api.nvim_list_tabpages()")
            .await
            .as_u64()
            .unwrap(),
        2
    );
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        2,
        "<C-w>T must move s5 without spawning a duplicate or destroying s5"
    );
    assert_eq!(h.current_buf().await, s5);
    assert_eq!(h.rt.active_session_id, Some(s5));

    h.input("i").await;
    h.run_command("echo TAG=$BREAK_PANE_TAG").await;
    assert!(
        h.buf_lines(s5).await.iter().any(|l| l == "TAG=intact_s5"),
        "s5 moved via <C-w>T must retain its shell process and env"
    );

    // 4. Internal helper splits (:NvshDiff and :NvshHistory) must not spawn spurious Session Buffers.
    h.input("<Esc>:NvshHistory<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect("opened History Buffer");
    h.pump_for(Duration::from_millis(80)).await;
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        2,
        ":NvshHistory must not spawn a spurious Session Buffer"
    );
    h.input("q").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.active_session_id == Some(s5)
    })
    .await
    .expect("closing History Buffer returned to s5");

    h.input("i").await;
    h.run_command("echo diff_two").await;
    h.input("<Esc>:NvshDiff<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert_eq!(
        h.rt.sessions.session_ids().len(),
        2,
        ":NvshDiff must not spawn a spurious Session Buffer"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn mirroring_visible_session_via_sbuffer_or_buffer_spawns_independent_session() {
    let dir_a = make_unique_temp_dir("mirror_a");
    let dir_b = make_unique_temp_dir("mirror_b");

    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;
    h.run_command(&format!("cd '{}'", dir_a.display())).await;

    // Create s2 in a second window and cd it to a distinct directory dir_b.
    h.input("<Esc>:vsplit<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("s2 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s2 = h.current_buf().await;
    h.run_command(&format!("cd '{}'", dir_b.display())).await;

    // 1. Attempting `:b <s1>` in s2's window must NOT mirror s1; it opens a fresh s3 inheriting s1's cwd (dir_a).
    h.input(&format!("<Esc>:b {s1}<CR>")).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 3
            && rt
                .active_session_id
                .is_some_and(|id| id != s1 && id != s2)
    })
    .await
    .expect(":b <visible_session> must spawn fresh independent session instead of mirroring");
    h.pump_for(Duration::from_millis(80)).await;
    let s3 = h.current_buf().await;

    // Window 1 still shows s1, Window 2 shows s3, and s2 stays alive hidden.
    assert!(h.rt.sessions.get(s1).is_some());
    assert!(h.rt.sessions.get(s2).is_some());
    let win_bufs: Vec<u64> = h
        .eval_lua(
            r#"
            local out = {}
            for _, w in ipairs(vim.api.nvim_list_wins()) do
              table.insert(out, vim.api.nvim_win_get_buf(w))
            end
            return out
            "#,
        )
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert_eq!(win_bufs.len(), 2);
    assert!(win_bufs.contains(&s1) && win_bufs.contains(&s3));
    assert_ne!(win_bufs[0], win_bufs[1]);

    h.run_command("pwd -P").await;
    assert!(
        h.buf_lines(s3)
            .await
            .iter()
            .any(|l| l == &dir_a.display().to_string()),
        ":b <visible_session> replacement must inherit target session's cwd ({})",
        dir_a.display()
    );

    // 2. Attempting `:sbuffer <s1>` must also NOT mirror s1; it spawns a fresh s4 inheriting s1's cwd (dir_a).
    h.input(&format!("<Esc>:sbuffer {s1}<CR>")).await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 4
            && rt
                .active_session_id
                .is_some_and(|id| id != s1 && id != s2 && id != s3)
    })
    .await
    .expect(":sbuffer <visible_session> must spawn fresh independent session instead of mirroring");
    h.pump_for(Duration::from_millis(80)).await;
    let s4 = h.current_buf().await;

    let all_unique = h
        .eval_lua(
            r#"
            local seen = {}
            for _, w in ipairs(vim.api.nvim_list_wins()) do
              local b = vim.api.nvim_win_get_buf(w)
              if seen[b] then return false end
              seen[b] = true
            end
            return true
            "#,
        )
        .await
        .as_bool()
        .unwrap();
    assert!(
        all_unique,
        "no Session Buffer may appear in two non-floating windows simultaneously"
    );

    h.run_command("pwd -P").await;
    assert!(
        h.buf_lines(s4)
            .await
            .iter()
            .any(|l| l == &dir_a.display().to_string()),
        ":sbuffer <visible_session> replacement must inherit target session's cwd ({})",
        dir_a.display()
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    h.shutdown().await;
}

#[tokio::test]
async fn file_buffer_coexistence_gf_and_tabs() {
    let tmp = std::env::temp_dir().join(format!("nvsh_ws_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let sample_file = tmp.join("hello.txt");
    std::fs::write(&sample_file, "file_buffer_payload\n").unwrap();

    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // cd into tmpdir and print relative filename so gf resolves via Session Buffer's synced cwd.
    h.run_command(&format!("cd '{}' && echo hello.txt", tmp.display()))
        .await;

    // Move to the output line containing "hello.txt" and press gf -> opens File Buffer.
    h.input("<Esc>2G0gf").await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect("switched into File Buffer");
    let file_lines = h.current_lines().await;
    assert_eq!(file_lines, vec!["file_buffer_payload"]);
    assert!(
        h.rt.sessions.get(s1).is_some(),
        "background Session Buffer stays alive while viewing File Buffer"
    );

    // Open a new Tab with a fresh Session Buffer via :NvshTabnew.
    h.input(":NvshTabnew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id.is_some()
    })
    .await
    .expect("new Tab Session Buffer created");
    let tab_count = h
        .eval_lua("return #vim.api.nvim_list_tabpages()")
        .await
        .as_u64()
        .unwrap();
    assert_eq!(tab_count, 2);

    let _ = std::fs::remove_dir_all(&tmp);
    h.shutdown().await;
}

#[tokio::test]
async fn shell_exit_terminates_only_that_session_buffer() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    h.input("<Esc>:NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.sessions.session_ids().len() == 2 && rt.active_session_id != Some(s1)
    })
    .await
    .expect("Session 2 created");
    h.pump_for(Duration::from_millis(60)).await;
    let s2 = h.current_buf().await;

    // Running `exit 0` inside Session 2 terminates Session 2 while preserving Session 1.
    h.input("exit 0<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions.get(s2).is_none() && rt.sessions.get(s1).is_some()
    })
    .await
    .expect("Session 2 terminated by exit 0");

    assert!(!h.rt.should_quit, "nvsh stays open while Session 1 lives");
    h.shutdown().await;
}

#[tokio::test]
async fn history_buffer_curates_persists_and_dispatches_commands() {
    let hist_file =
        std::env::temp_dir().join(format!("nvsh_hist_{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&hist_file);

    let mut h = DomainHarness::start_with_history(hist_file.clone()).await;
    let s1 = h.current_buf().await;

    h.run_command("echo first_hist").await;
    h.run_command("echo secret_cmd").await;
    h.run_command("echo keep_hist").await;

    // Open History Buffer via :NvshHistory.
    h.input("<Esc>:NvshHistory<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| rt.active_session_id.is_none())
        .await
        .expect("opened History Buffer");
    h.pump_for(Duration::from_millis(60)).await;

    let hist_lines = h.current_lines().await;
    assert_eq!(
        hist_lines,
        vec!["echo first_hist", "echo secret_cmd", "echo keep_hist"]
    );

    // Delete line 2 ("echo secret_cmd") with dd and persist via :w.
    h.input("2Gdd:w<CR>").await;
    h.pump_until(Duration::from_secs(3), |rt| {
        rt.history.entries() == ["echo first_hist", "echo keep_hist"]
    })
    .await
    .expect("history deletion synced");

    let persisted = std::fs::read_to_string(&hist_file).unwrap();
    assert!(!persisted.contains("secret_cmd"));
    assert!(persisted.contains("keep_hist"));

    // Dispatch line 1 ("echo first_hist") back into Session 1 by pressing Normal <CR>.
    h.input("1G<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.active_session_id == Some(s1)
            && rt
                .sessions
                .get(s1)
                .is_some_and(|s| s.lifecycle == nvsh::types::SessionLifecycle::Idle)
    })
    .await
    .expect("dispatched history entry executed");
    h.pump_for(Duration::from_millis(120)).await;

    let s1_lines = h.buf_lines(s1).await;
    assert_eq!(
        s1_lines.iter().filter(|l| l.as_str() == "first_hist").count(),
        2,
        "expected re-dispatched first_hist output in Session 1: {s1_lines:?}"
    );

    let _ = std::fs::remove_file(&hist_file);
    h.shutdown().await;
}

#[tokio::test]
async fn ctrl_d_on_empty_active_prompt_closes_session_and_exits_last_session() {
    let mut h = DomainHarness::start().await;
    let s1 = h.current_buf().await;

    // Create a second session.
    h.input("<Esc>:NvshNew<CR>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.active_session_id.is_some_and(|id| id != s1)
    })
    .await
    .expect("session 2 created");
    let s2 = h.current_buf().await;
    h.pump_for(Duration::from_millis(80)).await;

    // Non-empty indented line: Insert <C-d> unindents instead of closing session.
    h.input("  hello<C-d>").await;
    h.pump_for(Duration::from_millis(80)).await;
    assert!(!h.rt.should_quit);
    assert!(h.rt.sessions.get(s2).is_some());
    assert_eq!(
        h.buf_lines(s2).await.last().map(|s| s.as_str()),
        Some("hello"),
        "Insert <C-d> on non-empty indented Active Prompt must unindent"
    );

    // Clear Active Prompt to empty, enter Insert Mode, press <C-d> -> closes Session 2 cleanly without quitting nvsh.
    h.input("<Esc>ddi<C-d>").await;
    h.pump_until(Duration::from_secs(4), |rt| {
        rt.sessions.get(s2).is_none() && rt.active_session_id == Some(s1)
    })
    .await
    .expect("empty-prompt <C-d> closed session 2 and fell back to session 1");
    assert!(!h.rt.should_quit);
    assert!(
        h.rt.history.entries().is_empty(),
        "<C-d> EOF must not pollute HistoryStore with an 'exit' entry"
    );

    // Now Session 1 is the last buffer; pressing <C-d> in Insert Mode on empty Active Prompt exits nvsh!
    h.input("i<C-d>").await;
    h.pump_until(Duration::from_secs(4), |rt| rt.should_quit)
        .await
        .expect("empty-prompt <C-d> on last session must quit nvsh");

    h.shutdown().await;
}

#[tokio::test]
async fn quit_on_modified_file_buffer_triggers_e37_without_quitting_nvsh() {
    let mut h = DomainHarness::start().await;
    let sid = h.current_buf().await;

    // Open a standalone normal file buffer (single window), modify it, and attempt `:q`.
    h.input("<Esc>:enew<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let fbuf = h.current_buf().await;
    assert_ne!(fbuf, sid);
    h.eval_lua(&format!(
        r#"
        vim.bo[{fbuf}].buftype = ""
        vim.bo[{fbuf}].modifiable = true
        vim.api.nvim_buf_set_lines({fbuf}, 0, -1, false, {{ "unsaved edit" }})
        vim.bo[{fbuf}].modified = true
        return true
        "#
    ))
    .await;

    // #5: `:q` must be blocked by E37 instead of firing nvsh_quit prematurely.
    h.input("<Esc>:q<CR>").await;
    h.pump_for(Duration::from_millis(120)).await;
    assert!(!h.rt.should_quit, "VimLeavePre must not discard unsaved file buffer edits");
    // Dismiss hit-enter prompt if E37 wrapped across the test viewport width.
    h.input("<CR>").await;
    h.pump_for(Duration::from_millis(60)).await;
    let msgs = h
        .eval_lua(r#"return vim.api.nvim_exec2("messages", { output = true }).output"#)
        .await;
    assert!(
        msgs.as_str().unwrap_or("").contains("E37"),
        "expected E37 error message on :q of modified buffer, got: {msgs:?}"
    );

    h.eval_lua("vim.bo.modified = false; return true").await;
    h.shutdown().await;
}

#[tokio::test]
async fn history_buffer_round_trips_multiline_and_backslash_entries() {
    let mut h = DomainHarness::start().await;
    h.eval_lua(
        r#"
        local hist = require("nvsh.history")
        local orig = "printf '%s\\n' one\nprintf '%s\\n' two"
        local enc = hist.encode_history_entry(orig)
        assert(enc == "printf '%s\\\\n' one\\nprintf '%s\\\\n' two", "bad encode: " .. enc)
        local dec = hist.decode_history_entry(enc)
        assert(dec == orig, "bad decode: " .. dec)
        return true
        "#,
    )
    .await;

    // Seed history with multiline+backslash command, open nvsh://history, and confirm dispatch works.
    h.run_command("echo history_seed").await;
    h.input("<Esc>").await;
    h.eval_lua(
        r#"
        vim.schedule(function()
          local hist = require("nvsh.history")
          hist.open_history_buffer()
          local hbuf = require("nvsh.state").history_buf
          local orig = "printf '%s\\n' one\nprintf '%s\\n' two"
          vim.api.nvim_buf_set_lines(hbuf, -1, -1, false, { hist.encode_history_entry(orig) })
          vim.api.nvim_win_set_cursor(0, { vim.api.nvim_buf_line_count(hbuf), 0 })
        end)
        return true
        "#,
    )
    .await;
    h.pump_for(Duration::from_millis(120)).await;
    h.input("<CR>").await;
    h.pump_for(Duration::from_millis(350)).await;
    let lines = h.current_lines().await;
    assert!(
        lines.iter().any(|l| l == "one") && lines.iter().any(|l| l == "two"),
        "multiline history <CR> dispatch failed: {lines:?}"
    );

    h.shutdown().await;
}
