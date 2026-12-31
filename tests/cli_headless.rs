use std::io::Write;
use std::process::{Command, Stdio};

fn nvsh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nvsh")
}

#[test]
fn dash_c_executes_command_args_and_exit_code() {
    let out = Command::new(nvsh_bin())
        .args(["-c", "echo $((2 + 3))"])
        .output()
        .expect("run nvsh -c");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "5\n");

    let out = Command::new(nvsh_bin())
        .args(["-c", "echo \"$0:$1:$2\"", "myname", "foo", "bar"])
        .output()
        .expect("run nvsh -c with args");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "myname:foo:bar\n");

    let out = Command::new(nvsh_bin())
        .args(["-c", "exit 42"])
        .output()
        .expect("run nvsh -c exit 42");
    assert_eq!(out.status.code(), Some(42));
}

#[test]
fn script_file_and_missing_script_match_bash_contract() {
    let tmp = std::env::temp_dir().join(format!(
        "nvsh_headless_script_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let script = tmp.join("demo.sh");
    std::fs::write(&script, "printf '%s|%s\\n' \"$1\" \"$2\"\n").unwrap();

    let out = Command::new(nvsh_bin())
        .arg(&script)
        .args(["alpha", "beta"])
        .output()
        .expect("run script");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "alpha|beta\n");

    let missing = tmp.join("missing.sh");
    let out = Command::new(nvsh_bin())
        .arg(&missing)
        .output()
        .expect("run missing script");
    assert_eq!(out.status.code(), Some(127));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("No such file or directory"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn piped_stdin_executes_without_tui() {
    let mut child = Command::new(nvsh_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nvsh stdin");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"printf \"PIPE_OK\\n\"\n")
        .unwrap();
    let out = child.wait_with_output().expect("wait nvsh stdin");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "PIPE_OK\n");
}

#[test]
fn piped_stdin_does_not_starve_child_reading_stdin() {
    let mut child = Command::new(nvsh_bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn nvsh stdin cat");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"cat\nhello world\n")
        .unwrap();
    let out = child.wait_with_output().expect("wait nvsh stdin cat");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello world\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}
