use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use brush_core::openfiles::{self, OpenFile};
use brush_core::{ProcessGroupPolicy, Shell};
use tokio::sync::mpsc;

use crate::shell::NvshExtensions;
use crate::shell::ansi::AnsiParser;
use crate::shell::posix::ShellInitOptions;
use crate::types::{OutputLine, RcFileSpec, SessionId, ShellEvent};

fn is_var_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_var_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_valid_env_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty() && is_var_start(bytes[0]) && bytes[1..].iter().all(|&b| is_var_continue(b))
}

pub(crate) fn expand_rc_path(raw: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let rest = if raw == "~" || raw.starts_with("~/") {
        if let Some(home) = lookup("HOME").filter(|h| !h.is_empty()) {
            let trimmed = home.trim_end_matches('/');
            if raw == "~" {
                if trimmed.is_empty() {
                    out.push('/');
                } else {
                    out.push_str(trimmed);
                }
                ""
            } else {
                out.push_str(trimmed);
                &raw[1..]
            }
        } else {
            raw
        }
    } else {
        raw
    };

    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_dollar) = rest[i..].find('$') else {
            out.push_str(&rest[i..]);
            break;
        };
        out.push_str(&rest[i..i + rel_dollar]);
        i += rel_dollar;

        match bytes.get(i + 1) {
            Some(&b'{') => {
                if let Some(rel_close) = rest[i + 2..].find('}') {
                    let name = &rest[i + 2..i + 2 + rel_close];
                    if is_valid_env_var_name(name) {
                        if let Some(val) = lookup(name) {
                            out.push_str(&val);
                        }
                    } else {
                        out.push_str(&rest[i..i + 2 + rel_close + 1]);
                    }
                    i = i + 2 + rel_close + 1;
                } else {
                    out.push_str(&rest[i..]);
                    break;
                }
            }
            Some(&b) if is_var_start(b) => {
                let mut end = i + 2;
                while end < bytes.len() && is_var_continue(bytes[end]) {
                    end += 1;
                }
                let name = &rest[i + 1..end];
                if let Some(val) = lookup(name) {
                    out.push_str(&val);
                }
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }

    out
}

fn lookup_shell_env(shell: &Shell<NvshExtensions>, name: &str) -> Option<String> {
    shell
        .env()
        .get_str(name, shell)
        .map(std::borrow::Cow::into_owned)
        .or_else(|| std::env::var(name).ok())
}

async fn source_rc_file_captured(
    shell: &mut Shell<NvshExtensions>,
    path: &Path,
    session_id: SessionId,
) -> Vec<OutputLine> {
    let Ok((mut pipe_reader, pipe_writer)) = std::io::pipe() else {
        return vec![OutputLine {
            text: format!("nvsh: {}: failed to create output pipe", path.display()),
            spans: vec![],
        }];
    };

    let mut exec_params = shell.default_exec_params();
    exec_params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;
    if let Ok(null_fd) = openfiles::null() {
        exec_params.set_fd(0, null_fd);
    }
    let writer = Arc::new(pipe_writer);
    exec_params.set_fd(1, OpenFile::PipeWriter(Arc::clone(&writer)));
    exec_params.set_fd(2, OpenFile::PipeWriter(writer));

    enum RcReadEvent {
        Lines(Vec<OutputLine>),
        Done(Option<OutputLine>),
    }

    let (read_tx, read_rx) = std::sync::mpsc::channel::<RcReadEvent>();
    let _reader_spawned = std::thread::Builder::new()
        .name(format!("nvsh-rc-read-{session_id}"))
        .spawn(move || {
            let mut ansi = AnsiParser::new();
            let mut buf = [0u8; 4096];
            loop {
                match pipe_reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let parsed = ansi.feed(&buf[..n]);
                        if !parsed.completed_lines.is_empty()
                            && read_tx.send(RcReadEvent::Lines(parsed.completed_lines)).is_err()
                        {
                            return;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = read_tx.send(RcReadEvent::Done(ansi.flush_partial()));
        })
        .is_ok();

    let source_res = shell
        .source_script(path, std::iter::empty::<String>(), &exec_params)
        .await;
    drop(exec_params);

    // Drain output with a bounded post-source deadline so a background command spawned by an RC
    // file (inheriting the write end of the pipe) cannot deadlock startup waiting for EOF.
    let mut lines = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(80);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match read_rx.recv_timeout(remaining) {
            Ok(RcReadEvent::Lines(batch)) => lines.extend(batch),
            Ok(RcReadEvent::Done(partial)) => {
                if let Some(p) = partial {
                    lines.push(p);
                }
                break;
            }
            Err(_) => break,
        }
    }

    if let Err(e) = source_res {
        lines.push(OutputLine {
            text: format!("nvsh: {e}"),
            spans: vec![],
        });
    }

    lines
}

pub(crate) fn build_startup_rc_files(
    shell: &Shell<NvshExtensions>,
    opts: &ShellInitOptions,
    configured_rc_files: &[RcFileSpec],
) -> Vec<RcFileSpec> {
    let mut specs = Vec::new();

    if opts.login && !opts.no_profile {
        specs.push(RcFileSpec {
            path: "/etc/profile".to_string(),
            optional: true,
        });
        if opts.sh_mode {
            specs.push(RcFileSpec {
                path: "~/.profile".to_string(),
                optional: true,
            });
        } else {
            for candidate in ["~/.bash_profile", "~/.bash_login", "~/.profile"] {
                let expanded = expand_rc_path(candidate, |name| lookup_shell_env(shell, name));
                if Path::new(&expanded).exists() {
                    specs.push(RcFileSpec {
                        path: candidate.to_string(),
                        optional: true,
                    });
                    break;
                }
            }
        }
    }

    if shell.options().posix_mode && !opts.no_rc {
        if let Some(env_path) = crate::shell::posix::resolve_posix_env_path(shell) {
            specs.push(RcFileSpec {
                path: env_path.to_string_lossy().into_owned(),
                optional: true,
            });
        }
    } else if !opts.no_rc {
        specs.extend_from_slice(configured_rc_files);
    }

    specs
}

pub(crate) async fn load_rc_files(
    shell: &mut Shell<NvshExtensions>,
    session_id: SessionId,
    rc_files: &[RcFileSpec],
    active_pgid: &AtomicI32,
    event_tx: &mpsc::UnboundedSender<ShellEvent>,
) {
    let prev_cwd = shell.working_dir().to_string_lossy().into_owned();
    let mut active_labels: Vec<String> = Vec::new();
    let mut captured_lines: Vec<OutputLine> = Vec::new();

    for spec in rc_files {
        let expanded = expand_rc_path(&spec.path, |name| lookup_shell_env(shell, name));
        let path = Path::new(&expanded);
        if !path.exists() {
            if spec.optional {
                continue;
            }
            active_labels.push(spec.path.clone());
            captured_lines.push(OutputLine {
                text: format!("nvsh: {expanded}: No such file or directory"),
                spans: vec![],
            });
            continue;
        }

        active_labels.push(spec.path.clone());
        let lines = source_rc_file_captured(shell, path, session_id).await;
        captured_lines.extend(lines);
    }

    active_pgid.store(0, Ordering::Relaxed);

    let new_cwd = shell.working_dir().to_string_lossy().into_owned();
    if new_cwd != prev_cwd {
        let _ = event_tx.send(ShellEvent::CwdChanged {
            session_id,
            cwd: new_cwd,
        });
    }

    if !captured_lines.is_empty() {
        let _ = event_tx.send(ShellEvent::RcOutput {
            session_id,
            label: format!("source {}", active_labels.join(", ")),
            lines: captured_lines,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_rc_path_handles_tilde_env_vars_and_literals() {
        let env = |name: &str| -> Option<String> {
            match name {
                "HOME" => Some("/Users/dev/".to_string()),
                "XDG_CONFIG_HOME" => Some("/cfg".to_string()),
                "DIR" => Some("sub".to_string()),
                _ => None,
            }
        };

        assert_eq!(expand_rc_path("~", env), "/Users/dev");
        assert_eq!(expand_rc_path("~/.bashrc", env), "/Users/dev/.bashrc");
        assert_eq!(expand_rc_path("~other/.bashrc", env), "~other/.bashrc");
        assert_eq!(
            expand_rc_path("$XDG_CONFIG_HOME/nvsh/rc", env),
            "/cfg/nvsh/rc"
        );
        assert_eq!(
            expand_rc_path("${XDG_CONFIG_HOME}/nvsh/rc", env),
            "/cfg/nvsh/rc"
        );
        assert_eq!(expand_rc_path("${XDG_CONFIG_HOME}_rc", env), "/cfg_rc");
        assert_eq!(expand_rc_path("$UNSET/rc", env), "/rc");
        assert_eq!(expand_rc_path("${UNSET}/rc", env), "/rc");
        assert_eq!(
            expand_rc_path("~/$DIR/${XDG_CONFIG_HOME}/文件.sh", env),
            "/Users/dev/sub//cfg/文件.sh"
        );

        // Unclosed `${...` and invalid `$` expressions remain literal.
        assert_eq!(expand_rc_path("${UNCLOSED", env), "${UNCLOSED");
        assert_eq!(expand_rc_path("${}", env), "${}");
        assert_eq!(expand_rc_path("${123}", env), "${123}");
        assert_eq!(expand_rc_path("${FOO-bar}", env), "${FOO-bar}");
        assert_eq!(expand_rc_path("$/foo", env), "$/foo");
        assert_eq!(expand_rc_path("foo$", env), "foo$");
        assert_eq!(expand_rc_path("$1/foo", env), "$1/foo");

        // Root HOME="/" does not double-slash.
        let root_home = |name: &str| (name == "HOME").then(|| "/".to_string());
        assert_eq!(expand_rc_path("~", root_home), "/");
        assert_eq!(expand_rc_path("~/.bashrc", root_home), "/.bashrc");

        // Unset HOME leaves leading `~` intact.
        let no_home = |name: &str| (name == "DIR").then(|| "cfg".to_string());
        assert_eq!(expand_rc_path("~", no_home), "~");
        assert_eq!(expand_rc_path("~/.bashrc", no_home), "~/.bashrc");
        assert_eq!(expand_rc_path("~/$DIR/rc", no_home), "~/cfg/rc");

        // `$` inside HOME value is not double-expanded.
        let dollar_home = |name: &str| match name {
            "HOME" => Some("/Users/$DIR".to_string()),
            "DIR" => Some("expanded".to_string()),
            _ => None,
        };
        assert_eq!(expand_rc_path("~/rc", dollar_home), "/Users/$DIR/rc");
    }
}
