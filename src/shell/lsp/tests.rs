use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::extensions::DefaultShellExtensions;
use brush_core::{ProfileLoadBehavior, RcLoadBehavior, SourceInfo};
use tokio::sync::mpsc;

use crate::shell::ShellEngine;
use crate::types::{PromptTextEdit, ShellEvent, ShellRequest, TermSize};

use super::complete::*;
use super::diagnose::*;
use super::format::*;
use super::hover::*;
use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nvsh_lsp_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn new_test_shell(cwd: Option<&Path>) -> Shell<DefaultShellExtensions> {
        let mut shell = Shell::builder()
            .interactive(true)
            .rc(RcLoadBehavior::Skip)
            .profile(ProfileLoadBehavior::Skip)
            .default_builtins(BuiltinSet::BashMode)
            .build()
            .await
            .unwrap();
        if let Some(dir) = cwd {
            shell.set_working_dir(dir).unwrap();
        }
        shell
    }

    async fn exec_in_shell(shell: &mut Shell<DefaultShellExtensions>, cmd: &str) {
        let params = shell.default_exec_params();
        let source = SourceInfo::from("test");
        let res = shell.run_string(cmd, &source, &params).await.unwrap();
        assert!(
            res.is_success(),
            "setup command `{cmd}` failed with exit code {}",
            u8::from(res.exit_code)
        );
    }

    #[tokio::test]
    async fn completes_builtins_aliases_functions_and_path_commands() {
        let mut shell = new_test_shell(None).await;
        exec_in_shell(&mut shell, "alias nvsh_al_demo='echo hi'").await;
        exec_in_shell(&mut shell, "nvsh_fn_demo() { echo fn; }").await;

        // Builtin completion (`ech` -> `echo`).
        let items = complete_prompt(&mut shell, "ech", 0, 3).await;
        let echo_item = items
            .iter()
            .find(|i| i.label == "echo")
            .expect("expected builtin `echo`");
        assert_eq!(echo_item.kind, KIND_KEYWORD);
        assert_eq!(echo_item.line, 0);
        assert_eq!(echo_item.start_col, 0);
        assert_eq!(echo_item.end_col, 3);

        // Session alias completion.
        let items = complete_prompt(&mut shell, "nvsh_al_", 0, 8).await;
        let alias_item = items
            .iter()
            .find(|i| i.label == "nvsh_al_demo")
            .expect("expected alias `nvsh_al_demo`");
        assert_eq!(alias_item.kind, KIND_VALUE);
        assert_eq!(alias_item.detail.as_deref(), Some("alias: echo hi"));

        // Session function completion.
        let items = complete_prompt(&mut shell, "nvsh_fn_", 0, 8).await;
        let fn_item = items
            .iter()
            .find(|i| i.label == "nvsh_fn_demo")
            .expect("expected function `nvsh_fn_demo`");
        assert_eq!(fn_item.kind, KIND_FUNCTION);

        // External PATH command completion (e.g. `sh` or `env` exists on POSIX PATH).
        let items = complete_prompt(&mut shell, "echo hi | en", 0, 12).await;
        let env_item = items
            .iter()
            .find(|i| i.label == "env")
            .expect("expected PATH command `env` after pipe");
        assert_eq!(env_item.kind, KIND_MODULE);
        assert_eq!(env_item.start_col, 10);
        assert_eq!(env_item.end_col, 12);

        // Multi-line command completion keeps accurate 0-based line and byte columns.
        let text = "if true; then\n  nvsh_fn_";
        let items = complete_prompt(&mut shell, text, 1, 10).await;
        let ml_fn = items
            .iter()
            .find(|i| i.label == "nvsh_fn_demo")
            .expect("expected function completion on line 1");
        assert_eq!(ml_fn.line, 1);
        assert_eq!(ml_fn.start_col, 2);
        assert_eq!(ml_fn.end_col, 10);

        // Programmable completion spec (`complete -W`) works natively through brush-core.
        exec_in_shell(&mut shell, "complete -W 'start stop status' nvsh_svc").await;
        let items = complete_prompt(&mut shell, "nvsh_svc st", 0, 11).await;
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["start", "status", "stop"]);
        assert_eq!(items[0].start_col, 9);
        assert_eq!(items[0].end_col, 11);

        // UTF-8 multi-byte text before pipe keeps exact byte offsets.
        let utf8_prompt = "echo \"你好\" | en";
        let items = complete_prompt(&mut shell, utf8_prompt, 0, utf8_prompt.len()).await;
        let env_utf8 = items
            .iter()
            .find(|i| i.label == "env")
            .expect("expected `env` after UTF-8 pipe");
        assert_eq!(env_utf8.start_col, utf8_prompt.len() - 2);
        assert_eq!(env_utf8.end_col, utf8_prompt.len());
    }

    #[tokio::test]
    async fn completes_session_env_variables_both_exported_and_unexported() {
        let mut shell = new_test_shell(None).await;
        exec_in_shell(&mut shell, "export NVSH_EXP_TOKEN=exp_val").await;
        exec_in_shell(&mut shell, "NVSH_LOCAL_TOKEN=loc_val").await;

        // Unbraced `$VAR` completion.
        let items = complete_prompt(&mut shell, "echo $NVSH_", 0, 11).await;
        assert!(
            items
                .iter()
                .any(|i| i.label == "$NVSH_EXP_TOKEN" && i.kind == KIND_VARIABLE),
            "expected exported var, got {items:?}"
        );
        assert!(
            items
                .iter()
                .any(|i| i.label == "$NVSH_LOCAL_TOKEN" && i.kind == KIND_VARIABLE),
            "expected unexported var, got {items:?}"
        );
        let first = items.iter().find(|i| i.label == "$NVSH_EXP_TOKEN").unwrap();
        assert_eq!(first.start_col, 5);
        assert_eq!(first.end_col, 11);

        // Braced `${VAR` completion.
        let items = complete_prompt(&mut shell, "echo ${NVSH_EXP", 0, 15).await;
        let braced = items
            .iter()
            .find(|i| i.label == "${NVSH_EXP_TOKEN}")
            .expect("expected braced var completion");
        assert_eq!(braced.kind, KIND_VARIABLE);
        assert_eq!(braced.start_col, 5);
        assert_eq!(braced.end_col, 15);

        // Double-quoted variable completion replaces only the `$VAR` span.
        let items = complete_prompt(&mut shell, "echo \"hi $NVSH_EXP", 0, 18).await;
        let dq = items
            .iter()
            .find(|i| i.label == "$NVSH_EXP_TOKEN")
            .expect("expected var completion inside double quotes");
        assert_eq!(dq.start_col, 9);
        assert_eq!(dq.end_col, 18);

        // Single-quoted `$VAR` must NOT trigger variable completion.
        let items = complete_prompt(&mut shell, "echo '$NVSH_EXP", 0, 15).await;
        assert!(
            !items.iter().any(|i| i.label == "$NVSH_EXP_TOKEN"),
            "single quotes must not expand variables: {items:?}"
        );
    }

    #[tokio::test]
    async fn completes_session_isolated_files_and_filters_dirs_for_cd() {
        let dir_a = unique_temp_dir("cwd_a");
        let dir_b = unique_temp_dir("cwd_b");
        fs::create_dir(dir_a.join("alpha_dir")).unwrap();
        fs::write(dir_a.join("alpha_file.txt"), "a").unwrap();
        fs::create_dir(dir_b.join("beta_dir")).unwrap();
        fs::write(dir_b.join("beta_file.txt"), "b").unwrap();

        let mut shell_a = new_test_shell(Some(&dir_a)).await;
        let mut shell_b = new_test_shell(Some(&dir_b)).await;

        // Session A sees only alpha_* entries.
        let items_a = complete_prompt(&mut shell_a, "cat alpha_", 0, 10).await;
        assert!(
            items_a
                .iter()
                .any(|i| i.label == "alpha_dir/" && i.kind == KIND_FOLDER),
            "expected alpha_dir/ folder in session A, got {items_a:?}"
        );
        assert!(
            items_a
                .iter()
                .any(|i| i.label == "alpha_file.txt" && i.kind == KIND_FILE),
            "expected alpha_file.txt file in session A, got {items_a:?}"
        );
        assert!(!items_a.iter().any(|i| i.label.contains("beta")));

        // `cd ` filters strictly to directories.
        let cd_items = complete_prompt(&mut shell_a, "cd alpha_", 0, 9).await;
        assert_eq!(cd_items.len(), 1, "cd must return only dirs: {cd_items:?}");
        assert_eq!(cd_items[0].label, "alpha_dir/");
        assert_eq!(cd_items[0].kind, KIND_FOLDER);
        assert_eq!(cd_items[0].start_col, 3);
        assert_eq!(cd_items[0].end_col, 9);

        // Session B sees only beta_* entries.
        let items_b = complete_prompt(&mut shell_b, "cat beta_", 0, 9).await;
        assert!(items_b.iter().any(|i| i.label == "beta_file.txt"));
        assert!(!items_b.iter().any(|i| i.label.contains("alpha")));

        let _ = fs::remove_dir_all(dir_a);
        let _ = fs::remove_dir_all(dir_b);
    }

    #[tokio::test]
    async fn diagnoses_syntax_errors_without_false_positives_on_incomplete_input() {
        let shell = new_test_shell(None).await;

        // Empty / whitespace prompt -> no diagnostics.
        assert!(diagnose_prompt(&shell, "", 0, 0).is_empty());
        assert!(diagnose_prompt(&shell, "   \n  ", 1, 2).is_empty());

        // Incomplete multi-line prompts -> no false positives.
        assert!(diagnose_prompt(&shell, "if true; then", 0, 13).is_empty());
        assert!(diagnose_prompt(&shell, "if true; then\n  echo hi", 1, 9).is_empty());
        assert!(diagnose_prompt(&shell, "echo \"unclosed", 0, 14).is_empty());
        assert!(diagnose_prompt(&shell, "echo hi |", 0, 9).is_empty());
        assert!(diagnose_prompt(&shell, "echo hi \\", 0, 9).is_empty());

        // Genuine syntax errors emit Error (severity 1) with source "nvsh".
        let diags = diagnose_prompt(&shell, ";;", 0, 2);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, SEVERITY_ERROR);
        assert_eq!(diags[0].source, "nvsh");
        assert_eq!(diags[0].start_line, 0);
        assert_eq!(diags[0].start_col, 0);
        assert_eq!(diags[0].end_col, 2);

        let diags = diagnose_prompt(&shell, "echo hi\n;;", 1, 2);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, SEVERITY_ERROR);
        assert_eq!(diags[0].start_line, 1);
        assert_eq!(diags[0].start_col, 0);
    }

    #[tokio::test]
    async fn diagnoses_unknown_commands_respecting_cursor_and_live_definitions() {
        let mut shell = new_test_shell(None).await;

        // Suppressed while cursor is inside or at end of command word.
        assert!(diagnose_prompt(&shell, "nvsh_missing_cmd", 0, 16).is_empty());
        assert!(diagnose_prompt(&shell, "nvsh_missing_cmd", 0, 5).is_empty());

        // Emitted as Warning (severity 2) once cursor moves past space.
        let diags = diagnose_prompt(&shell, "nvsh_missing_cmd ", 0, 17);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, SEVERITY_WARNING);
        assert_eq!(diags[0].source, "nvsh");
        assert_eq!(diags[0].message, "command not found: nvsh_missing_cmd");
        assert_eq!(diags[0].start_line, 0);
        assert_eq!(diags[0].start_col, 0);
        assert_eq!(diags[0].end_line, 0);
        assert_eq!(diags[0].end_col, 16);

        // Dynamic words and pure assignments are skipped.
        assert!(diagnose_prompt(&shell, "$DYNAMIC_CMD arg", 0, 16).is_empty());
        assert!(diagnose_prompt(&shell, "FOO=bar ", 0, 8).is_empty());

        // Prefix assignment before unknown command still catches the command word.
        let diags = diagnose_prompt(&shell, "FOO=1 nvsh_missing_cmd arg", 0, 26);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].start_col, 6);
        assert_eq!(diags[0].end_col, 22);

        // Unknown command nested inside compound command is caught at exact byte span.
        let nested = "if true; then nvsh_nested_bad arg; fi";
        let diags = diagnose_prompt(&shell, nested, 0, nested.len());
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "command not found: nvsh_nested_bad");
        assert_eq!(&nested[diags[0].start_col..diags[0].end_col], "nvsh_nested_bad");

        // Cleared once defined as an alias.
        exec_in_shell(&mut shell, "alias nvsh_missing_cmd='echo ok'").await;
        assert!(diagnose_prompt(&shell, "nvsh_missing_cmd ", 0, 17).is_empty());

        // Also cleared once defined as a function.
        let diags = diagnose_prompt(&shell, "nvsh_missing_fn arg", 0, 19);
        assert_eq!(diags.len(), 1);
        exec_in_shell(&mut shell, "nvsh_missing_fn() { echo ok; }").await;
        assert!(diagnose_prompt(&shell, "nvsh_missing_fn arg", 0, 19).is_empty());
    }

    #[tokio::test]
    async fn hovers_builtin_alias_function_path_cmd_env_var_and_file_path() {
        let dir = unique_temp_dir("hover");
        fs::write(dir.join("notes.txt"), "hello world").unwrap();
        let mut shell = new_test_shell(Some(&dir)).await;

        exec_in_shell(&mut shell, "alias ll='ls -la'").await;
        exec_in_shell(&mut shell, "greet() { echo hi; }").await;
        exec_in_shell(&mut shell, "export API_TOKEN=super-secret-raw-value").await;

        // Builtin hover.
        let h = hover_prompt(&shell, "cd /tmp", 0, 0).expect("hover builtin");
        assert!(h.markdown.contains("**Builtin** `cd`"), "got {}", h.markdown);
        assert_eq!((h.start_line, h.start_col, h.end_line, h.end_col), (0, 0, 0, 2));

        // Alias hover.
        let h = hover_prompt(&shell, "ll /tmp", 0, 1).expect("hover alias");
        assert!(h.markdown.contains("**Alias** `ll`"), "got {}", h.markdown);
        assert!(h.markdown.contains("ls -la"), "got {}", h.markdown);
        assert_eq!((h.start_col, h.end_col), (0, 2));

        // Function hover.
        let h = hover_prompt(&shell, "greet world", 0, 2).expect("hover func");
        assert!(h.markdown.contains("**Function** `greet`"), "got {}", h.markdown);
        assert!(h.markdown.contains("echo hi"), "got {}", h.markdown);
        assert_eq!((h.start_col, h.end_col), (0, 5));

        // PATH command hover.
        let h = hover_prompt(&shell, "env", 0, 1).expect("hover PATH command");
        assert!(h.markdown.contains("**Command** `env`"), "got {}", h.markdown);
        assert!(h.markdown.contains("Path:"), "got {}", h.markdown);

        // Env var hover shows ACTUAL value without redaction (`$VAR` and `${VAR}`).
        let h = hover_prompt(&shell, "echo $API_TOKEN", 0, 7).expect("hover $VAR");
        assert!(h.markdown.contains("$API_TOKEN"), "got {}", h.markdown);
        assert!(h.markdown.contains("exported"), "got {}", h.markdown);
        assert!(
            h.markdown.contains("super-secret-raw-value"),
            "must show actual value without redaction: {}",
            h.markdown
        );
        assert_eq!((h.start_col, h.end_col), (5, 15));

        let h = hover_prompt(&shell, "echo ${API_TOKEN}", 0, 10).expect("hover ${VAR}");
        assert!(h.markdown.contains("super-secret-raw-value"));
        assert_eq!((h.start_col, h.end_col), (5, 17));

        // Long variable value is truncated cleanly without redaction.
        let long_val = "x".repeat(700);
        exec_in_shell(&mut shell, &format!("LONG_VAR={long_val}")).await;
        let h = hover_prompt(&shell, "echo $LONG_VAR", 0, 7).expect("hover long var");
        assert!(h.markdown.contains(&"x".repeat(512)));
        assert!(h.markdown.contains("..."));
        assert!(!h.markdown.contains(&"x".repeat(513)));

        // File path hover under session working_dir.
        let h = hover_prompt(&shell, "cat notes.txt", 0, 6).expect("hover file");
        assert!(h.markdown.contains("**File** `notes.txt`"), "got {}", h.markdown);
        assert!(h.markdown.contains("11 bytes"), "got {}", h.markdown);
        assert_eq!((h.start_col, h.end_col), (4, 13));

        // Unknown token / whitespace -> None.
        assert!(hover_prompt(&shell, "echo   ", 0, 5).is_none());
        assert!(hover_prompt(&shell, "definitely_no_such_thing_xyz", 0, 3).is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shell_engine_returns_empty_lsp_response_while_command_is_running() {
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(99, None, TermSize::default(), event_tx, &[])
            .await
            .unwrap();
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });

        // Start a command that runs briefly.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 1,
                command: "sleep 0.3".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Send an LSP request while running -> must receive an immediate empty response before Finished.
        req_tx
            .send(ShellRequest::Lsp {
                req_id: 7,
                request: PromptLspRequest::Complete {
                    text: "ech".to_string(),
                    line: 0,
                    col: 3,
                },
            })
            .unwrap();

        let ev = tokio::time::timeout(Duration::from_millis(200), event_rx.recv())
            .await
            .expect("expected immediate empty LSP response while running")
            .unwrap();
        match ev {
            ShellEvent::LspResponse {
                session_id,
                req_id,
                response,
            } => {
                assert_eq!(session_id, 99);
                assert_eq!(req_id, 7);
                assert_eq!(response, PromptLspResponse::Completion(Vec::new()));
            }
            other => panic!("expected LspResponse, got {other:?}"),
        }

        // Wait for command to finish, then verify idle LSP works normally.
        loop {
            if matches!(
                tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                ShellEvent::Finished { cmd_id: 1, .. }
            ) {
                break;
            }
        }

        req_tx
            .send(ShellRequest::Lsp {
                req_id: 8,
                request: PromptLspRequest::Complete {
                    text: "ech".to_string(),
                    line: 0,
                    col: 3,
                },
            })
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev {
            ShellEvent::LspResponse {
                session_id: 99,
                req_id: 8,
                response: PromptLspResponse::Completion(items),
            } => {
                assert!(items.iter().any(|i| i.label == "echo"));
            }
            other => panic!("expected non-empty LspResponse when idle, got {other:?}"),
        }

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    fn apply_text_edits(text: &str, edits: &[PromptTextEdit]) -> String {
        let mut lines: Vec<String> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
            .collect();
        // Apply from bottom to top so single-line edits never shift earlier line indices.
        let mut sorted = edits.to_vec();
        sorted.sort_by(|a, b| {
            b.start_line
                .cmp(&a.start_line)
                .then_with(|| b.start_col.cmp(&a.start_col))
        });
        for edit in sorted {
            assert_eq!(edit.start_line, edit.end_line);
            let line = &mut lines[edit.start_line];
            line.replace_range(edit.start_col..edit.end_col, &edit.new_text);
        }
        lines.join("\n")
    }

    #[tokio::test]
    async fn formats_if_elif_else_loops_case_functions_subshells_and_continuations() {
        let shell = new_test_shell(None).await;

        // Nested if / elif / else / fi plus single-line if.
        let raw_if = "\
if true; then
echo a
if false; then
echo nested
fi
elif false; then
echo b
else
echo c
fi
if true; then echo inline; fi
echo after";
        let expected_if = "\
if true; then
  echo a
  if false; then
    echo nested
  fi
elif false; then
  echo b
else
  echo c
fi
if true; then echo inline; fi
echo after";
        let edits = format_prompt(&shell, raw_if, 2, true);
        assert_eq!(apply_text_edits(raw_if, &edits), expected_if);
        // Formatting is idempotent.
        assert!(format_prompt(&shell, expected_if, 2, true).is_empty());

        // for / while / until / select loops including arithmetic for.
        let raw_loops = "\
for x in 1 2 3; do
while true; do
until false; do
select s in a b; do
for ((i=0; i<3; i++)); do
echo \"$x $s $i\"
done
done
done
done
done";
        let expected_loops = "\
for x in 1 2 3; do
  while true; do
    until false; do
      select s in a b; do
        for ((i=0; i<3; i++)); do
          echo \"$x $s $i\"
        done
      done
    done
  done
done";
        let edits = format_prompt(&shell, raw_loops, 2, true);
        assert_eq!(apply_text_edits(raw_loops, &edits), expected_loops);

        // case / in / arms / ;; / ;& / ;;& / POSIX (pat) / single-line arm / keyword arm / esac.
        let raw_case = "\
case \"$1\" in
start|run)
echo starting
;;
(stop)
echo stopping
;&
fi)
echo keyword-arm
;;&
quick) echo one-liner ;;
*)
echo fallback
esac";
        let expected_case = "\
case \"$1\" in
  start|run)
    echo starting
    ;;
  (stop)
    echo stopping
    ;&
  fi)
    echo keyword-arm
    ;;&
  quick) echo one-liner ;;
  *)
    echo fallback
esac";
        let edits = format_prompt(&shell, raw_case, 2, true);
        assert_eq!(apply_text_edits(raw_case, &edits), expected_case);

        // Functions, brace groups, subshells, and multiline arrays.
        let raw_blocks = "\
foo() {
echo fn
}
function bar {
(
echo sub
)
}
arr=(
one
two
)";
        let expected_blocks = "\
foo() {
  echo fn
}
function bar {
  (
    echo sub
  )
}
arr=(
  one
  two
)";
        let edits = format_prompt(&shell, raw_blocks, 2, true);
        assert_eq!(apply_text_edits(raw_blocks, &edits), expected_blocks);

        // Pipe, logical operators, and backslash continuations do not compound and respect blocks.
        let raw_cont = "\
if true; then
cmd1 |
cmd2 |&
cmd3 &&
cmd4 ||
cmd5
echo a \\
b \\
c
echo after
fi";
        let expected_cont = "\
if true; then
  cmd1 |
    cmd2 |&
    cmd3 &&
    cmd4 ||
    cmd5
  echo a \\
    b \\
    c
  echo after
fi";
        let edits = format_prompt(&shell, raw_cont, 2, true);
        assert_eq!(apply_text_edits(raw_cont, &edits), expected_cont);

        // Comments, quoted keywords, escaped backslashes, and arithmetic `<<` do not mislead indent.
        let raw_tricky = "\
if (( 1 << 2 )); then # comment | \\
# fi done } ) \"unclosed
echo \"then\" 'do' '{' \"|\" \\\\
echo still_inside
fi";
        let expected_tricky = "\
if (( 1 << 2 )); then # comment | \\
  # fi done } ) \"unclosed
  echo \"then\" 'do' '{' \"|\" \\\\
  echo still_inside
fi";
        let edits = format_prompt(&shell, raw_tricky, 2, true);
        assert_eq!(apply_text_edits(raw_tricky, &edits), expected_tricky);

        // Empty lines stay empty and whitespace-only lines outside literals are stripped; tabs work.
        let raw_tabs = "if true; then\n\n   \necho hi\nfi";
        let expected_tabs = "if true; then\n\n\n\techo hi\nfi";
        let edits = format_prompt(&shell, raw_tabs, 4, false);
        assert_eq!(apply_text_edits(raw_tabs, &edits), expected_tabs);
    }

    #[tokio::test]
    async fn on_type_format_indents_newlines_dedents_closers_and_avoids_noops() {
        let shell = new_test_shell(None).await;

        // Newline after opener indents the fresh empty line.
        let text = "if true; then\n";
        let edits = on_type_format_prompt(&shell, text, 1, 0, "\n", 2, true);
        assert_eq!(
            edits,
            vec![PromptTextEdit {
                start_line: 1,
                start_col: 0,
                end_line: 1,
                end_col: 0,
                new_text: "  ".to_string(),
            }]
        );

        // Dedent closing keywords & braces / parens on the targeted line only.
        for (input, line, ch, expected_line) in [
            ("if true; then\n  echo hi\n  fi", 2, "i", "fi"),
            ("for x in 1; do\n  echo $x\n  done", 2, "e", "done"),
            ("foo() {\n  echo hi\n  }", 2, "}", "}"),
            ("(\n  echo hi\n  )", 2, ")", ")"),
            ("if true; then\n  echo a\n  else", 2, "e", "else"),
            ("if true; then\n  echo a\n  elif false", 2, "f", "elif false"),
            ("case $x in\n  a)\n    echo 1\n    ;;\n  esac", 4, "c", "esac"),
        ] {
            let edits = on_type_format_prompt(&shell, input, line, 0, ch, 2, true);
            assert_eq!(edits.len(), 1, "expected dedent edit for {input:?}");
            assert_eq!(edits[0].start_line, line);
            assert_eq!(edits[0].new_text, "");
            let formatted = apply_text_edits(input, &edits);
            let result_line = formatted.split('\n').nth(line).unwrap();
            assert_eq!(result_line, expected_line);
        }

        // Only the targeted line is edited even if earlier lines are misindented.
        let partial = "if true; then\necho a\n  fi";
        let edits = on_type_format_prompt(&shell, partial, 2, 4, "i", 2, true);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].start_line, 2);

        // No-op edit avoided when indentation already matches.
        assert!(
            on_type_format_prompt(&shell, "if true; then\n  echo a", 1, 8, "a", 2, true).is_empty()
        );
        // Line 0 and out-of-range lines return no edits.
        assert!(on_type_format_prompt(&shell, "  echo a", 0, 2, "e", 2, true).is_empty());
        assert!(on_type_format_prompt(&shell, "if true; then", 5, 0, "\n", 2, true).is_empty());

        // Block opener with trailing backslash does not double-indent.
        let bs_open = "if true; then \\\n";
        let edits = on_type_format_prompt(&shell, bs_open, 1, 0, "\n", 2, true);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "  ");
    }

    #[tokio::test]
    async fn format_and_on_type_preserve_indentation_inside_quotes_and_heredocs() {
        let shell = new_test_shell(None).await;

        // Unclosed double quote, single quote, ANSI-C quote, and backquote do not indent.
        for prompt in [
            "if true; then\n  echo \"hello\n",
            "if true; then\n  echo 'hello\n",
            "if true; then\n  echo $'hello\n",
            "if true; then\n  echo `hello\n",
        ] {
            assert!(
                on_type_format_prompt(&shell, prompt, 2, 0, "\n", 2, true).is_empty(),
                "must not indent inside unclosed quote: {prompt:?}"
            );
        }

        // Heredoc body lines and terminator are never modified, while lines after terminator are.
        let raw_heredoc = "\
if true; then
cat <<EOF
body line 1
  if false; then
   
EOF
echo after_heredoc
fi";
        let expected_heredoc = "\
if true; then
  cat <<EOF
body line 1
  if false; then
   
EOF
  echo after_heredoc
fi";
        let edits = format_prompt(&shell, raw_heredoc, 2, true);
        assert_eq!(apply_text_edits(raw_heredoc, &edits), expected_heredoc);

        // on_type_format inside heredoc body returns no edits.
        assert!(
            on_type_format_prompt(&shell, "if true; then\n  cat <<EOF\n", 2, 0, "\n", 2, true)
                .is_empty()
        );

        // Multi-line double-quoted and single-quoted literals preserve inner indentation verbatim.
        let raw_quoted = "\
if true; then
echo \"line1
raw_inner
  kept_spaces\"
echo 'single1
  kept_single'
echo after
fi";
        let expected_quoted = "\
if true; then
  echo \"line1
raw_inner
  kept_spaces\"
  echo 'single1
  kept_single'
  echo after
fi";
        let edits = format_prompt(&shell, raw_quoted, 2, true);
        assert_eq!(apply_text_edits(raw_quoted, &edits), expected_quoted);
    }

    #[tokio::test]
    async fn handle_lsp_request_and_empty_response_support_format_variants() {
        let mut shell = new_test_shell(None).await;

        let fmt_req = PromptLspRequest::Format {
            text: "if true; then\necho hi\nfi".to_string(),
            tab_size: 2,
            insert_spaces: true,
        };
        assert_eq!(
            empty_response(&fmt_req),
            PromptLspResponse::Edits(Vec::new())
        );
        let resp = handle_lsp_request(&mut shell, fmt_req).await;
        assert_eq!(
            resp,
            PromptLspResponse::Edits(vec![PromptTextEdit {
                start_line: 1,
                start_col: 0,
                end_line: 1,
                end_col: 0,
                new_text: "  ".to_string(),
            }])
        );

        let otf_req = PromptLspRequest::OnTypeFormat {
            text: "if true; then\n  fi".to_string(),
            line: 1,
            col: 4,
            ch: "i".to_string(),
            tab_size: 2,
            insert_spaces: true,
        };
        assert_eq!(
            empty_response(&otf_req),
            PromptLspResponse::Edits(Vec::new())
        );
        let resp = handle_lsp_request(&mut shell, otf_req).await;
        assert_eq!(
            resp,
            PromptLspResponse::Edits(vec![PromptTextEdit {
                start_line: 1,
                start_col: 0,
                end_line: 1,
                end_col: 2,
                new_text: String::new(),
            }])
        );
    }

    #[tokio::test]
    async fn diagnose_prompt_accepts_bare_job_spec_shortcuts() {
        let shell = new_test_shell(None).await;
        for prompt in ["%", "%+", "%%", "%-", "%1", "%tail", "%?ansi.rs", "%1 &", "% &"] {
            let diags = diagnose_prompt(&shell, prompt, 0, prompt.len());
            assert!(
                diags.is_empty(),
                "expected no diagnostics for job spec {prompt:?}, got {diags:?}"
            );
        }
    }

    #[tokio::test]
    async fn semantic_tokens_cover_shell_constructs_and_cursor_aware_unknowns() {
        use super::semantic_tokens::{
            MOD_DEFAULT_LIBRARY, MOD_UNKNOWN, TOK_COMMENT, TOK_FUNCTION, TOK_KEYWORD, TOK_NUMBER,
            TOK_OPERATOR, TOK_PARAMETER, TOK_STRING, TOK_VARIABLE,
        };

        let mut shell = new_test_shell(None).await;
        exec_in_shell(
            &mut shell,
            "my_sem_alias() { echo ok; }\nalias sem_al='echo hi'\n",
        )
        .await;

        let prompt = r#"FOO=1 if echo "hi $HOME" 'raw' -n 42 2>&1 && sem_al; then nope_cmd_xyz; fi # note"#;
        let tok_slice = |t: &crate::types::PromptSemanticToken| &prompt[t.start_col..t.start_col + t.length];

        // Cursor off `nope_cmd_xyz` -> marked with MOD_UNKNOWN.
        let tokens = semantic_tokens_prompt(&shell, prompt, Some(0), Some(0));
        let find = |needle: &str| {
            tokens
                .iter()
                .find(|t| tok_slice(t) == needle)
                .unwrap_or_else(|| panic!("missing token {needle:?} in {tokens:?}"))
        };

        assert_eq!((find("FOO").token_type, find("FOO").token_modifiers), (TOK_VARIABLE, 0));
        assert_eq!(find("=").token_type, TOK_OPERATOR);
        assert_eq!(find("1").token_type, TOK_NUMBER);
        assert_eq!(find("if").token_type, TOK_KEYWORD);
        assert_eq!(
            (find("echo").token_type, find("echo").token_modifiers),
            (TOK_FUNCTION, MOD_DEFAULT_LIBRARY)
        );
        assert_eq!(find("\"hi ").token_type, TOK_STRING);
        assert_eq!(find("$HOME").token_type, TOK_VARIABLE);
        assert_eq!(find("'raw'").token_type, TOK_STRING);
        assert_eq!(find("-n").token_type, TOK_PARAMETER);
        assert_eq!(find("42").token_type, TOK_NUMBER);
        assert_eq!(find("2>&").token_type, TOK_OPERATOR);
        assert_eq!(find("&&").token_type, TOK_OPERATOR);
        assert_eq!(
            (find("sem_al").token_type, find("sem_al").token_modifiers),
            (TOK_FUNCTION, MOD_DEFAULT_LIBRARY)
        );
        assert_eq!(find("then").token_type, TOK_KEYWORD);
        let nope = find("nope_cmd_xyz");
        assert_eq!((nope.token_type, nope.token_modifiers), (TOK_FUNCTION, MOD_UNKNOWN));
        assert_eq!(find("fi").token_type, TOK_KEYWORD);
        assert_eq!(find("# note").token_type, TOK_COMMENT);

        // Cursor directly on `nope_cmd_xyz` suppresses MOD_UNKNOWN while typing.
        let nope_start = prompt.find("nope_cmd_xyz").unwrap();
        let tokens_typing =
            semantic_tokens_prompt(&shell, prompt, Some(0), Some(nope_start + 4));
        let nope_typing = tokens_typing
            .iter()
            .find(|t| tok_slice(t) == "nope_cmd_xyz")
            .unwrap();
        assert_eq!(
            (nope_typing.token_type, nope_typing.token_modifiers),
            (TOK_FUNCTION, 0)
        );

        // Local function definitions, multiline blocks, and unclosed quotes never panic.
        let multi = "foo() {\n  echo \"$USER\n}\nfoo";
        let mtoks = semantic_tokens_prompt(&shell, multi, None, None);
        assert!(mtoks.iter().any(|t| t.line == 0 && t.token_type == TOK_FUNCTION));
        assert!(mtoks.iter().any(|t| t.line == 1 && t.token_type == TOK_VARIABLE));
        assert!(mtoks.iter().any(|t| t.line == 1 && t.token_type == TOK_STRING));
    }

    #[tokio::test]
    async fn semantic_tokens_handle_unquoted_vars_heredocs_and_case_arms() {
        use super::semantic_tokens::{
            MOD_DEFAULT_LIBRARY, MOD_UNKNOWN, TOK_FUNCTION, TOK_KEYWORD, TOK_STRING, TOK_VARIABLE,
        };

        let shell = new_test_shell(None).await;

        // #20: unquoted `$HOME`, `${USER}`, and `$MY_CMD`.
        let vars = "echo $HOME ${USER}\n$MY_CMD arg";
        let vlines: Vec<&str> = vars.split('\n').collect();
        let vtoks = semantic_tokens_prompt(&shell, vars, None, None);
        let vslice = |t: &crate::types::PromptSemanticToken| {
            &vlines[t.line][t.start_col..t.start_col + t.length]
        };
        assert!(
            vtoks
                .iter()
                .any(|t| vslice(t) == "$HOME" && t.token_type == TOK_VARIABLE),
            "missing $HOME var token: {vtoks:?}"
        );
        assert!(
            vtoks
                .iter()
                .any(|t| vslice(t) == "${USER}" && t.token_type == TOK_VARIABLE),
            "missing ${{USER}} var token: {vtoks:?}"
        );
        let my_cmd = vtoks
            .iter()
            .find(|t| vslice(t) == "$MY_CMD")
            .expect("missing $MY_CMD token");
        assert_eq!((my_cmd.token_type, my_cmd.token_modifiers), (TOK_VARIABLE, 0));

        // #21: heredoc body and terminator never flagged unknown; unquoted expands vars, quoted does not.
        let hd = "cat <<EOF\nhello $USER\nnot_a_cmd\nEOF\ncat <<'END'\n$RAW\nEND";
        let hlines: Vec<&str> = hd.split('\n').collect();
        let htoks = semantic_tokens_prompt(&shell, hd, None, None);
        let hslice = |t: &crate::types::PromptSemanticToken| {
            &hlines[t.line][t.start_col..t.start_col + t.length]
        };
        assert!(
            !htoks.iter().any(|t| t.token_modifiers & MOD_UNKNOWN != 0),
            "heredoc body/terminator must not be MOD_UNKNOWN: {htoks:?}"
        );
        assert!(htoks.iter().any(|t| t.line == 1 && hslice(t) == "$USER" && t.token_type == TOK_VARIABLE));
        assert!(htoks.iter().any(|t| t.line == 3 && hslice(t) == "EOF" && t.token_type == TOK_KEYWORD));
        assert!(htoks.iter().any(|t| t.line == 5 && hslice(t) == "$RAW" && t.token_type == TOK_STRING));
        assert!(htoks.iter().any(|t| t.line == 6 && hslice(t) == "END" && t.token_type == TOK_KEYWORD));

        // #21: case patterns are never flagged unknown, and commands right after `)` get TOK_FUNCTION.
        let cs = "case $x in\n  foo_pat) echo ok ;;\n  bar_pat) printf '%s' hi ;;\nesac";
        let clines: Vec<&str> = cs.split('\n').collect();
        let ctoks = semantic_tokens_prompt(&shell, cs, None, None);
        let cslice = |t: &crate::types::PromptSemanticToken| {
            &clines[t.line][t.start_col..t.start_col + t.length]
        };
        assert!(
            !ctoks.iter().any(|t| t.token_modifiers & MOD_UNKNOWN != 0),
            "case patterns must not be MOD_UNKNOWN: {ctoks:?}"
        );
        assert!(ctoks.iter().any(|t| {
            t.line == 1 && cslice(t) == "echo" && t.token_type == TOK_FUNCTION && t.token_modifiers == MOD_DEFAULT_LIBRARY
        }));
        assert!(ctoks.iter().any(|t| {
            t.line == 2 && cslice(t) == "printf" && t.token_type == TOK_FUNCTION && t.token_modifiers == MOD_DEFAULT_LIBRARY
        }));
        assert!(ctoks.iter().any(|t| t.line == 3 && cslice(t) == "esac" && t.token_type == TOK_KEYWORD));
    }
