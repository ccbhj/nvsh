use std::path::PathBuf;

use crate::shell::headless::{HeadlessMode, HeadlessOptions};
use crate::shell::posix::{ShellInitOptions, validate_set_o_name};

/// Exit condition produced by CLI parsing before launching the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliExit {
    Help,
    Version,
    Error(u8, String),
}

/// Parsed command-line arguments prior to TTY classification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedCli {
    pub use_user_nvim: bool,
    pub init_lua_override: Option<String>,
    pub command_string: Option<String>,
    pub read_stdin: bool,
    pub shell: ShellInitOptions,
    pub operands: Vec<String>,
}

/// Concrete launch destination after classifying CLI flags and stdin TTY state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    Interactive {
        use_user_nvim: bool,
        init_lua_override: Option<String>,
        shell: ShellInitOptions,
    },
    Headless(HeadlessOptions),
}

pub const HELP_TEXT: &str = "\
nvsh - Vim-native interactive Rust shell

Usage:
  nvsh [OPTIONS] [-c COMMAND [command_name [argument ...]]]
  nvsh [OPTIONS] -s [argument ...]
  nvsh [OPTIONS] [script_file [argument ...]]

Shell options (POSIX sh compatible):
  -c COMMAND             Execute COMMAND string non-interactively
  -s                     Read commands from standard input
  -i                     Force interactive mode
  -l, --login            Act as a login shell
  -a/-b/-e/-f/-h/-m/-n/-t/-u/-v/-x/-C/-B/-H/-P  (and + equivalents)
  -o OPTION / +o OPTION  Set or unset named shell option
  --posix                Enable POSIX mode (Bash-compatible builtins)
  --sh                   Enable strict POSIX sh mode (same as argv[0]=sh)
  --no-rc, --norc        Skip loading shell RC / $ENV files
  --noprofile            Skip loading login profile files

nvsh options:
  --init <PATH>          Override Neovim init script path (note: -u is POSIX nounset)
  --use-user-nvim        Inherit ~/.config/nvim instead of ~/.config/nvsh
  --help                 Print this help message
  -V, --version          Print version information
";

fn argv0_basename(argv0: &str) -> &str {
    argv0.rsplit('/').next().unwrap_or(argv0)
}

/// Parse `argv` (including `argv[0]`) according to POSIX `sh` CLI conventions.
///
/// Short flags `-h` (`hashall`), `-v` (`verbose`), and `-u` (`nounset`) follow POSIX `sh`
/// rather than conventional CLI help/version/init flags.
pub fn parse_cli(argv: &[String]) -> Result<ParsedCli, CliExit> {
    let mut parsed = ParsedCli::default();

    let prog = argv.first().map(String::as_str).unwrap_or("nvsh");
    parsed.shell.shell_name = Some(prog.to_string());

    let mut base = argv0_basename(prog);
    if let Some(stripped) = base.strip_prefix('-') {
        parsed.shell.login = true;
        base = stripped;
    }
    if base == "sh" {
        parsed.shell.sh_mode = true;
        parsed.shell.posix = true;
    }

    let mut i = 1usize;
    let mut command_mode = false;
    while i < argv.len() {
        let arg = argv[i].as_str();

        if arg == "--" || arg == "-" {
            i += 1;
            break;
        }

        if let Some(long) = arg.strip_prefix("--") {
            match long {
                "help" => return Err(CliExit::Help),
                "version" => return Err(CliExit::Version),
                "posix" => parsed.shell.posix = true,
                "sh" => {
                    parsed.shell.sh_mode = true;
                    parsed.shell.posix = true;
                }
                "login" => parsed.shell.login = true,
                "no-rc" | "norc" => parsed.shell.no_rc = true,
                "noprofile" => parsed.shell.no_profile = true,
                "use-user-nvim" => parsed.use_user_nvim = true,
                "init" => {
                    i += 1;
                    let Some(val) = argv.get(i) else {
                        return Err(CliExit::Error(
                            2,
                            "nvsh: --init: option requires an argument".to_string(),
                        ));
                    };
                    parsed.init_lua_override = Some(val.clone());
                }
                _ if long.starts_with("init=") => {
                    parsed.init_lua_override = Some(long["init=".len()..].to_string());
                }
                _ => {
                    return Err(CliExit::Error(
                        2,
                        format!("nvsh: --{long}: invalid option"),
                    ));
                }
            }
            i += 1;
            continue;
        }

        let (enable, cluster) = if let Some(rest) = arg.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = arg.strip_prefix('+') {
            (false, rest)
        } else {
            break;
        };

        if cluster.is_empty() {
            break;
        }

        let mut chars = cluster.chars();
        while let Some(ch) = chars.next() {
            match ch {
                'a' => parsed.shell.allexport = Some(enable),
                'b' => parsed.shell.notify = Some(enable),
                'e' => parsed.shell.errexit = Some(enable),
                'f' => parsed.shell.noglob = Some(enable),
                'h' => parsed.shell.hashall = Some(enable),
                'm' => parsed.shell.monitor = Some(enable),
                'n' => parsed.shell.noexec = Some(enable),
                't' => parsed.shell.onecmd = Some(enable),
                'u' => parsed.shell.nounset = Some(enable),
                'v' => parsed.shell.verbose = Some(enable),
                'x' => parsed.shell.xtrace = Some(enable),
                'C' => parsed.shell.noclobber = Some(enable),
                'B' => parsed.shell.braceexpand = Some(enable),
                'H' => parsed.shell.histexpand = Some(enable),
                'P' => parsed.shell.physical = Some(enable),
                's' => parsed.read_stdin = enable,
                'i' => parsed.shell.force_interactive = enable,
                'l' if enable => parsed.shell.login = true,
                'V' if enable => return Err(CliExit::Version),
                'c' if enable => {
                    command_mode = true;
                }
                'o' => {
                    let inline: String = chars.by_ref().collect();
                    let opt_name = if !inline.is_empty() {
                        inline
                    } else {
                        i += 1;
                        let Some(val) = argv.get(i) else {
                            let prefix = if enable { '-' } else { '+' };
                            return Err(CliExit::Error(
                                2,
                                format!("nvsh: {prefix}o: option requires an argument"),
                            ));
                        };
                        val.clone()
                    };
                    if !validate_set_o_name(&opt_name) {
                        return Err(CliExit::Error(
                            2,
                            format!("nvsh: {opt_name}: invalid option name"),
                        ));
                    }
                    parsed.shell.o_ops.push((opt_name, enable));
                    break;
                }
                _ => {
                    let prefix = if enable { '-' } else { '+' };
                    return Err(CliExit::Error(
                        2,
                        format!("nvsh: {prefix}{ch}: invalid option"),
                    ));
                }
            }
        }

        i += 1;
    }

    if i < argv.len() {
        if command_mode {
            parsed.command_string = Some(argv[i].clone());
            i += 1;
        }
        if i < argv.len() {
            parsed.operands = argv[i..].to_vec();
        }
    } else if command_mode {
        return Err(CliExit::Error(
            2,
            "nvsh: -c: option requires an argument".to_string(),
        ));
    }

    Ok(parsed)
}

/// Classify parsed CLI arguments and terminal status into interactive vs headless execution.
pub fn classify_launch(mut parsed: ParsedCli, stdin_is_tty: bool) -> LaunchMode {
    if let Some(command) = parsed.command_string.take() {
        if let Some((name, rest)) = parsed.operands.split_first() {
            parsed.shell.shell_name = Some(name.clone());
            parsed.shell.shell_args = rest.to_vec();
        }
        return LaunchMode::Headless(HeadlessOptions {
            mode: HeadlessMode::Command { command },
            shell: parsed.shell,
        });
    }

    if parsed.read_stdin {
        parsed.shell.shell_args = parsed.operands;
        if stdin_is_tty && parsed.shell.force_interactive {
            return LaunchMode::Interactive {
                use_user_nvim: parsed.use_user_nvim,
                init_lua_override: parsed.init_lua_override,
                shell: parsed.shell,
            };
        }
        return LaunchMode::Headless(HeadlessOptions {
            mode: HeadlessMode::Stdin,
            shell: parsed.shell,
        });
    }

    if let Some((script, rest)) = parsed.operands.split_first() {
        let path = PathBuf::from(script);
        parsed.shell.shell_name = Some(script.clone());
        parsed.shell.shell_args = rest.to_vec();
        return LaunchMode::Headless(HeadlessOptions {
            mode: HeadlessMode::Script { path },
            shell: parsed.shell,
        });
    }

    if !stdin_is_tty {
        return LaunchMode::Headless(HeadlessOptions {
            mode: HeadlessMode::Stdin,
            shell: parsed.shell,
        });
    }

    LaunchMode::Interactive {
        use_user_nvim: parsed.use_user_nvim,
        init_lua_override: parsed.init_lua_override,
        shell: parsed.shell,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parses_combined_posix_short_flags_and_command() {
        let parsed = parse_cli(&s(&["nvsh", "-euc", "echo $x", "my0", "a1", "a2"])).unwrap();
        assert_eq!(parsed.shell.errexit, Some(true));
        assert_eq!(parsed.shell.nounset, Some(true));
        assert_eq!(parsed.command_string.as_deref(), Some("echo $x"));
        assert_eq!(parsed.operands, s(&["my0", "a1", "a2"]));

        match classify_launch(parsed, true) {
            LaunchMode::Headless(opts) => {
                assert_eq!(
                    opts.mode,
                    HeadlessMode::Command {
                        command: "echo $x".to_string()
                    }
                );
                assert_eq!(opts.shell.shell_name.as_deref(), Some("my0"));
                assert_eq!(opts.shell.shell_args, s(&["a1", "a2"]));
            }
            LaunchMode::Interactive { .. } => panic!("expected headless"),
        }
    }

    #[test]
    fn parses_plus_flags_and_ordered_o_options() {
        let parsed = parse_cli(&s(&[
            "nvsh",
            "-o",
            "errexit",
            "+o",
            "errexit",
            "-u",
            "+u",
            "-opipefail",
            "-c",
            "true",
        ]))
        .unwrap();
        assert_eq!(
            parsed.shell.o_ops,
            vec![
                ("errexit".to_string(), true),
                ("errexit".to_string(), false),
                ("pipefail".to_string(), true),
            ]
        );
        assert_eq!(parsed.shell.nounset, Some(false));
    }

    #[test]
    fn parses_stdin_mode_and_option_terminators() {
        let parsed = parse_cli(&s(&["nvsh", "-s", "--", "-x", "arg2"])).unwrap();
        assert!(parsed.read_stdin);
        assert_eq!(parsed.operands, s(&["-x", "arg2"]));
        match classify_launch(parsed, true) {
            LaunchMode::Headless(opts) => {
                assert_eq!(opts.mode, HeadlessMode::Stdin);
                assert_eq!(opts.shell.shell_args, s(&["-x", "arg2"]));
            }
            LaunchMode::Interactive { .. } => panic!("expected headless stdin"),
        }

        let dash = parse_cli(&s(&["nvsh", "-", "script.sh", "arg1"])).unwrap();
        assert_eq!(dash.operands, s(&["script.sh", "arg1"]));
    }

    #[test]
    fn detects_argv0_sh_and_login_prefix() {
        let parsed = parse_cli(&s(&["/usr/local/bin/sh", "-c", "true"])).unwrap();
        assert!(parsed.shell.sh_mode);
        assert!(parsed.shell.posix);
        assert!(!parsed.shell.login);

        let login_sh = parse_cli(&s(&["-sh"])).unwrap();
        assert!(login_sh.shell.sh_mode);
        assert!(login_sh.shell.posix);
        assert!(login_sh.shell.login);
    }

    #[test]
    fn handles_dash_c_as_posix_flag_allowing_terminators_and_later_options() {
        let p1 = parse_cli(&s(&["sh", "-c", "-", "echo OK"])).unwrap();
        assert_eq!(p1.command_string.as_deref(), Some("echo OK"));
        assert!(p1.operands.is_empty());

        let p2 = parse_cli(&s(&["sh", "-c", "--", "echo OK", "name0"])).unwrap();
        assert_eq!(p2.command_string.as_deref(), Some("echo OK"));
        assert_eq!(p2.operands, s(&["name0"]));

        let p3 = parse_cli(&s(&["sh", "-c", "-e", "false; echo NO"])).unwrap();
        assert_eq!(p3.shell.errexit, Some(true));
        assert_eq!(p3.command_string.as_deref(), Some("false; echo NO"));
    }

    #[test]
    fn separates_init_long_flag_from_posix_u_and_rejects_bad_flags() {
        let parsed = parse_cli(&s(&["nvsh", "--init", "/tmp/init.lua", "-u", "-c", "true"])).unwrap();
        assert_eq!(parsed.init_lua_override.as_deref(), Some("/tmp/init.lua"));
        assert_eq!(parsed.shell.nounset, Some(true));

        let parsed_eq = parse_cli(&s(&["nvsh", "--init=/tmp/a.lua"])).unwrap();
        assert_eq!(parsed_eq.init_lua_override.as_deref(), Some("/tmp/a.lua"));

        assert_eq!(
            parse_cli(&s(&["nvsh", "-Z"])),
            Err(CliExit::Error(2, "nvsh: -Z: invalid option".to_string()))
        );
        assert_eq!(
            parse_cli(&s(&["nvsh", "+c", "true"])),
            Err(CliExit::Error(2, "nvsh: +c: invalid option".to_string()))
        );
        assert_eq!(
            parse_cli(&s(&["nvsh", "-o", "nonexistent_opt"])),
            Err(CliExit::Error(
                2,
                "nvsh: nonexistent_opt: invalid option name".to_string()
            ))
        );
        assert_eq!(
            parse_cli(&s(&["nvsh", "-c"])),
            Err(CliExit::Error(
                2,
                "nvsh: -c: option requires an argument".to_string()
            ))
        );
        assert_eq!(parse_cli(&s(&["nvsh", "--help"])), Err(CliExit::Help));
        assert_eq!(parse_cli(&s(&["nvsh", "-V"])), Err(CliExit::Version));
        assert_eq!(parse_cli(&s(&["nvsh", "--version"])), Err(CliExit::Version));
        // POSIX reserves -h (hashall) and -v (verbose).
        let hv = parse_cli(&s(&["nvsh", "-hv"])).unwrap();
        assert_eq!(hv.shell.hashall, Some(true));
        assert_eq!(hv.shell.verbose, Some(true));
    }
}
