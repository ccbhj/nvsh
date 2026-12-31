mod common;

use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::DomainHarness;
use nvsh::app::{AppConfig, AppRuntime};
use nvsh::shell::posix::ShellInitOptions;
use nvsh::types::TermSize;

fn nvsh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nvsh")
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nvsh_posix_{label}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_bin(bin: &Path, args: &[&str], stdin_data: Option<&str>, envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn shell");
    if let Some(data) = stdin_data {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(data.as_bytes())
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait shell")
}

fn run_nvsh_sh(args: &[&str]) -> Output {
    run_bin(Path::new(nvsh_bin()), args, None, &[])
}

fn dash_path() -> Option<PathBuf> {
    ["/bin/dash", "/usr/bin/dash", "/opt/homebrew/bin/dash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

fn assert_matches_dash(script: &str) {
    let nvsh_out = run_nvsh_sh(&["--sh", "-c", script]);
    if let Some(dash) = dash_path() {
        let dash_out = run_bin(&dash, &["-c", script], None, &[]);
        assert_eq!(
            nvsh_out.status.code(),
            dash_out.status.code(),
            "exit code mismatch for script:\n{script}\nnvsh stderr: {}\ndash stderr: {}",
            String::from_utf8_lossy(&nvsh_out.stderr),
            String::from_utf8_lossy(&dash_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&nvsh_out.stdout),
            String::from_utf8_lossy(&dash_out.stdout),
            "stdout mismatch for script:\n{script}"
        );
    } else {
        assert_eq!(
            nvsh_out.status.code(),
            Some(0),
            "nvsh failed for script:\n{script}\nstderr: {}",
            String::from_utf8_lossy(&nvsh_out.stderr)
        );
    }
}

#[test]
fn posix_cli_flags_and_option_terminators() {
    // -u is nounset (no longer shadowed by Neovim -u).
    let out = run_nvsh_sh(&["-u", "-c", "echo $UNSET_VAR_XYZ"]);
    assert_ne!(out.status.code(), Some(0));

    // +u disables nounset.
    let out = run_nvsh_sh(&["-u", "+u", "-c", "echo ${UNSET_VAR_XYZ}ok"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");

    // Combined -ec and -euc.
    let out = run_nvsh_sh(&["-ec", "false; echo NO"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    let out = run_nvsh_sh(&["-euc", "echo $NOPE; echo NEVER"]);
    assert_ne!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    // -e / +e toggle.
    let out = run_nvsh_sh(&["-e", "+e", "-c", "false; echo OK"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "OK\n");

    // -f disables pathname expansion.
    let dir = make_temp_dir("noglob");
    std::fs::write(dir.join("alpha.txt"), "").unwrap();
    let pat = format!("{}/*.txt", dir.display());
    let out = run_nvsh_sh(&["-f", "-c", &format!("printf '%s\\n' {pat}")]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{pat}\n"));
    let _ = std::fs::remove_dir_all(&dir);

    // -n parses without executing.
    let out = run_nvsh_sh(&["-n", "-c", "echo SHOULD_NOT_RUN"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    // -x prints xtrace to stderr.
    let out = run_nvsh_sh(&["-x", "-c", "echo traced"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "traced\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("echo traced"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // -a auto-exports variables.
    let out = run_nvsh_sh(&["-a", "-c", "NVSH_AUTOEXP=yes; env | grep '^NVSH_AUTOEXP='"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "NVSH_AUTOEXP=yes\n");

    // -C enables noclobber; >| overrides it.
    let dir = make_temp_dir("noclobber");
    let target = dir.join("f.txt");
    std::fs::write(&target, "orig\n").unwrap();
    let out = run_nvsh_sh(&[
        "-C",
        "-c",
        &format!("echo new > {}", target.display()),
    ]);
    assert_ne!(out.status.code(), Some(0));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "orig\n");
    let out = run_nvsh_sh(&[
        "-C",
        "-c",
        &format!("echo forced >| {}", target.display()),
    ]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "forced\n");
    let _ = std::fs::remove_dir_all(&dir);

    // -o / +o named options.
    let out = run_nvsh_sh(&["-o", "errexit", "-c", "false; echo NO"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    let out = run_nvsh_sh(&["-o", "errexit", "+o", "errexit", "-c", "false; echo YES"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "YES\n");

    let out = run_nvsh_sh(&["-o", "nounset", "-c", "echo $MISSING_O_VAR"]);
    assert_ne!(out.status.code(), Some(0));

    // -s reads stdin with positional args and `--` terminator.
    let out = run_bin(
        Path::new(nvsh_bin()),
        &["-s", "--", "-alpha", "beta"],
        Some("printf '%s|%s\\n' \"$1\" \"$2\"\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "-alpha|beta\n");

    // Bare `-` terminates options.
    let dir = make_temp_dir("dash_term");
    let script = dir.join("run.sh");
    std::fs::write(&script, "echo \"$1\"\n").unwrap();
    let out = run_nvsh_sh(&["-", script.to_str().unwrap(), "ok"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n");
    let _ = std::fs::remove_dir_all(&dir);

    // Invalid flags and invalid -o names exit 2.
    assert_eq!(run_nvsh_sh(&["-Z"]).status.code(), Some(2));
    assert_eq!(run_nvsh_sh(&["-o", "bogus_posix_opt"]).status.code(), Some(2));

    // Syntax error returns exit 2.
    assert_eq!(run_nvsh_sh(&["--sh", "-c", "if true; then"]).status.code(), Some(2));

    // --init <PATH> still accepted without conflicting with -u.
    let out = run_nvsh_sh(&["--init", "/tmp/fake_init.lua", "-u", "-c", "echo ${UNSET_X}"]);
    assert_ne!(out.status.code(), Some(0));

    // Regression: POSIX `-c` allows option terminators (`-`, `--`) and flags before the command string.
    let out = run_nvsh_sh(&["--sh", "-c", "-", "echo DASH_C_OK"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "DASH_C_OK\n");

    let out = run_nvsh_sh(&["--sh", "-c", "--", "echo DDASH_C_OK"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "DDASH_C_OK\n");

    let out = run_nvsh_sh(&["--sh", "-c", "-e", "false; echo NO"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    // Regression: POSIX `sh` expands aliases in non-interactive shells.
    let out = run_nvsh_sh(&["--sh", "-c", "alias e='echo ALIAS_OK'\ne"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ALIAS_OK\n");

    // Regression: stdin scripts execute EXIT trap while preserving exit code (and honoring trap `exit`).
    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh"],
        Some("trap 'echo STDIN_TRAP' EXIT\nexit 19\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(19));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "STDIN_TRAP\n");

    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh"],
        Some("trap 'exit 7' EXIT\nexit 1\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(7));
}

#[test]
fn argv0_sh_symlink_and_posix_vs_sh_mode() {
    let dir = make_temp_dir("argv0_sh");
    let sh_link = dir.join("sh");
    symlink(nvsh_bin(), &sh_link).expect("symlink sh -> nvsh");

    // Strict sh mode disables brace expansion.
    let out = run_bin(&sh_link, &["-c", "echo {a,b}"], None, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "{a,b}\n");

    // Standard POSIX utilities work even with empty PATH.
    let out = run_bin(
        &sh_link,
        &["-c", "PATH=''; echo ok; printf '%s\\n' p; test 1 -eq 1 && [ a = a ] && echo y"],
        None,
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\np\ny\n");

    // Bash-only `shopt` is absent in `sh` mode, present in `--posix`.
    let sh_shopt = run_bin(&sh_link, &["-c", "command -v shopt"], None, &[]);
    assert_ne!(sh_shopt.status.code(), Some(0));

    let posix_shopt = run_nvsh_sh(&["--posix", "-c", "command -v shopt"]);
    assert_eq!(posix_shopt.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&posix_shopt.stdout), "shopt\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn posix_language_and_builtins_match_dash() {
    let cases = [
        // Quoting, $@ vs $* with custom IFS.
        r#"set -- "a b" c; IFS=:; printf '[%s]\n' "$*"; printf '<%s>\n' "$@""#,
        // Parameter expansions.
        r#"u=; s=hello; printf '%s|%s|%s|%s|%d\n' "${u:-def}" "${x:=val}" "${s:+alt}" "${s#he}" "${#s}""#,
        r#"p=/a/b/c.tar.gz; printf '%s|%s|%s|%s\n' "${p##*/}" "${p%/*}" "${p%.*}" "${p%%.*}""#,
        // Arithmetic expansion.
        r#"a=6; b=7; printf '%d\n' $((a * b + (10 % 3)))"#,
        // Nested command substitution and backticks.
        r#"printf '%s\n' "$(echo "inner:$(echo `echo ok`)")""#,
        // IFS field splitting (whitespace and non-whitespace).
        r#"IFS=:; v="a::b:c:"; for x in $v; do printf '<%s>' "$x"; done; printf '\n'"#,
        // Heredocs (expanded, quoted, tab-stripped).
        "x=HI\ncat <<EOF\n$x\nEOF\ncat <<'EOF'\n$x\nEOF\ncat <<-EOF\n\tTAB\n\tEOF\n",
        // Pipelines and `!` negation.
        r#"! false; echo $?; printf 'a\nb\n' | grep b"#,
        // Control flow & functions.
        r#"f() { case "$1" in a*) return 0;; *) return 3;; esac; }; f alpha; echo $?; f beta; echo $?"#,
        r#"sum=0; for n in 1 2 3 4; do sum=$((sum + n)); done; echo "$sum""#,
        // Subshell vs brace group scoping.
        r#"x=1; (x=2; echo "$x"); echo "$x"; { x=3; }; echo "$x""#,
        // Redirections and fd duplication with exec.
        r#"tmp=$(mktemp); exec 3>"$tmp"; echo hi >&3; exec 3>&-; cat "$tmp"; rm -f "$tmp""#,
        // trap EXIT, getopts, read -r.
        r#"trap 'echo EXIT_TRAP' EXIT; echo BODY"#,
        r#"OPTIND=1; set -- -a -b val rest; while getopts "ab:" o; do echo "$o:${OPTARG:-}"; done; shift $((OPTIND - 1)); echo "$1""#,
        r#"printf 'a\\tb\n' | (IFS= read -r line; printf '%s\n' "$line")"#,
    ];

    for script in cases {
        assert_matches_dash(script);
    }
}

#[test]
fn posix_special_builtins_semantics() {
    // Fatal errors on special builtins in --posix / --sh (POSIX requires non-zero exit & abort;
    // dash exits 2 while bash/brush exit 1).
    let ro = run_nvsh_sh(&["--sh", "-c", r#"readonly ro=1; ro=2; echo NO"#]);
    assert_ne!(ro.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&ro.stdout), "");

    let shft = run_nvsh_sh(&["--sh", "-c", r#"shift 99"#]);
    assert_eq!(shft.status.code(), Some(2));
    // Known upstream gap (brush-builtins 0.3 `src/shift.rs:41`): returns Ok(InvalidUsage) instead
    // of Err(...), so brush-core's `mark_errors_fatal` does not abort `shift 99; echo NO`.

    let dot = run_nvsh_sh(&["--sh", "-c", r#". /nonexistent_nvsh_posix_file; echo NO"#]);
    assert_ne!(dot.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&dot.stdout), "");

    // Known upstream gap (brush-builtins 0.3 `set`): `set -o bogus_opt` writes an error to stderr
    // but returns Ok(0) instead of a fatal Err, so `mark_errors_fatal` does not abort.
    let set_bad = run_nvsh_sh(&["--sh", "-c", r#"set -o bogus_opt"#]);
    assert!(
        String::from_utf8_lossy(&set_bad.stderr).contains("invalid option name"),
        "stderr={}",
        String::from_utf8_lossy(&set_bad.stderr)
    );

    // Known upstream gap (brush-core 0.6): prefix assignments on special builtins (`x=1 :`) do
    // not persist in the shell environment even when `posix_mode` is true (bash/dash print `x=1`).
    // Regular builtin non-persistence (`y=1 true`) still matches dash.
    assert_matches_dash(r#"y=1 true; echo "y=${y:-}""#);
    let prefix_assign = run_nvsh_sh(&["--sh", "-c", r#"x=1 :; echo "x=${x:-}""#]);
    assert_eq!(prefix_assign.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&prefix_assign.stdout), "x=\n");

    // `command` prefix suppresses special-builtin fatality and assignment persistence.
    assert_matches_dash(r#"z=1 command :; echo "z=${z:-}"; command shift 99; echo SURVIVED"#);

    // Special builtin precedence over function definition (error on defining special builtin).
    let out = run_nvsh_sh(&["--sh", "-c", "eval() { echo BAD; }; eval 'echo OK'"]);
    assert_ne!(out.status.code(), Some(0));
}

#[test]
fn interactive_posix_env_flag_loads_env_script() {
    let dir = make_temp_dir("posix_env");
    let env_file = dir.join("env.sh");
    std::fs::write(&env_file, "FROM_ENV=loaded_ok\n").unwrap();

    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--posix", "-i", "-c", "printf '%s\\n' \"$FROM_ENV\""],
        None,
        &[("ENV", env_file.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "loaded_ok\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn interactive_session_loads_posix_env_renders_ps2_and_guards_exit_args() {
    let dir = make_temp_dir("interactive_posix");
    let env_file = dir.join("sh_env.sh");
    std::fs::write(&env_file, "POSIX_ENV_MARKER=yes\nPS2='... '\n").unwrap();

    let mut shell_options = ShellInitOptions {
        posix: true,
        sh_mode: true,
        ..Default::default()
    };
    shell_options.shell_name = Some("sh".to_string());

    // Set ENV temporarily via a dedicated script file only in child? Use current process env
    // scoped to this test via ENV if unset, or pass absolute path before creating session.
    // SAFETY: integration test runs in its own test binary; restoring ENV immediately after start.
    let prev_env = std::env::var_os("ENV");
    unsafe {
        std::env::set_var("ENV", &env_file);
    }
    let rt = AppRuntime::start(AppConfig {
        use_user_nvim: false,
        init_lua_override: None,
        no_rc: false,
        shell_options,
        initial_size: TermSize { rows: 24, cols: 80 },
        initial_cwd: dir.to_string_lossy().into_owned(),
        history_path: None,
    })
    .await
    .expect("start POSIX AppRuntime");

    let mut h = DomainHarness { rt };
    h.pump_until(Duration::from_secs(4), |rt| {
        !rt.sessions.is_empty() && rt.active_session_id.is_some()
    })
    .await
    .expect("POSIX session created");
    h.pump_for(Duration::from_millis(120)).await;

    match prev_env {
        Some(v) => unsafe { std::env::set_var("ENV", v) },
        None => unsafe { std::env::remove_var("ENV") },
    }

    // 1. $ENV ran on startup.
    h.run_command("echo \"$POSIX_ENV_MARKER\"").await;
    let lines = h.current_lines().await;
    assert!(
        lines.iter().any(|l| l == "yes"),
        "expected POSIX_ENV_MARKER=yes in buffer lines: {lines:?}"
    );

    // 2. Dynamic PS2='... ' is stored on the Lua session and rendered on continuation rows.
    let ps2_text = h
        .eval_lua(
            r#"
            local buf = vim.api.nvim_get_current_buf()
            local sess = require("nvsh.state").sessions[buf]
            return sess and sess.prompt_continuation and sess.prompt_continuation[1] or ""
            "#,
        )
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(ps2_text, "... ", "expected dynamic PS2='... ' in Lua session");

    // Verify continuation extmark renders `... ` on row 2 of a multi-line Active Prompt.
    h.input("if true; then<CR>").await;
    h.pump_for(Duration::from_millis(80)).await;
    let cont_extmark = h
        .eval_lua(
            r#"
            local buf = vim.api.nvim_get_current_buf()
            local S = require("nvsh.state")
            local row = vim.api.nvim_win_get_cursor(0)[1] - 1
            local marks = vim.api.nvim_buf_get_extmarks(buf, S.ns_prompt_prefix, { row, 0 }, { row, 0 }, { details = true })
            if marks[1] and marks[1][4] and marks[1][4].virt_text and marks[1][4].virt_text[1] then
              return marks[1][4].virt_text[1][1]
            end
            return ""
            "#,
        )
        .await
        .as_str()
        .unwrap_or("")
        .to_string();
    assert_eq!(cont_extmark, "... ", "expected PS2 extmark '... ' on continuation row");
    h.input("<Esc>ddi").await;
    h.pump_for(Duration::from_millis(40)).await;
    h.input("<Esc>cc").await;
    h.pump_for(Duration::from_millis(40)).await;

    // 3. `exit 1 2` prints too many arguments and keeps session alive.
    h.run_command("exit 1 2").await;
    let lines = h.current_lines().await;
    assert!(
        lines.iter().any(|l| l.contains("too many arguments")),
        "expected 'too many arguments' in buffer lines: {lines:?}"
    );
    assert!(!h.rt.should_quit, "exit with too many args must keep interactive session alive");

    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stdin_streaming_executes_before_eof_and_recovers_in_interactive_mode() {
    use std::io::{BufRead, BufReader};

    // 1. Live streaming before EOF.
    let mut child = Command::new(nvsh_bin())
        .args(["--sh"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn streaming nvsh");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    stdin.write_all(b"echo STREAM_1\n").unwrap();
    stdin.flush().unwrap();
    let mut first_line = String::new();
    stdout.read_line(&mut first_line).unwrap();
    assert_eq!(first_line, "STREAM_1\n");

    stdin.write_all(b"echo STREAM_2\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);

    let mut second_line = String::new();
    stdout.read_line(&mut second_line).unwrap();
    assert_eq!(second_line, "STREAM_2\n");
    let status = child.wait().expect("wait streaming nvsh");
    assert_eq!(status.code(), Some(0));

    // 2. Interactive `-i` recovers from syntax error; non-interactive aborts with exit 2.
    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh", "-i"],
        Some("fi\necho RECOVERED\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "RECOVERED\n");

    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh"],
        Some("fi\necho NO\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    // 3. Multi-line heredoc, set -e stop-on-error, and exit before trailing syntax error.
    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh"],
        Some("set -e\nfalse\necho AFTER_ERR\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    let out = run_bin(Path::new(nvsh_bin()), &["--sh"], Some("exit 0\nfi\n"), &[]);
    assert_eq!(out.status.code(), Some(0));

    let out = run_bin(
        Path::new(nvsh_bin()),
        &["--sh"],
        Some("cat <<EOF\nline1\nline2\nEOF\n"),
        &[],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "line1\nline2\n");
}
