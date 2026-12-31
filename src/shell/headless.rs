use std::io;
use std::os::unix::io::RawFd;
use std::path::PathBuf;

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::extensions::DefaultShellExtensions;
use brush_core::traps::TrapSignal;
use brush_core::{
    ExecutionExitCode, ExecutionResult, ProcessGroupPolicy, ProfileLoadBehavior, RcLoadBehavior,
    Shell, SourceInfo,
};

use crate::shell::plan::is_command_complete;
use crate::shell::posix::{
    ShellInitOptions, apply_runtime_options, posix_sh_builtins, resolve_posix_env_path,
};

/// Non-interactive execution mode when `nvsh` is invoked as a script runner or `$SHELL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessMode {
    Command { command: String },
    Script { path: PathBuf },
    Stdin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessOptions {
    pub mode: HeadlessMode,
    pub shell: ShellInitOptions,
}

/// Execute a command string, script file, or piped stdin directly through `brush-core`,
/// inheriting native stdio and returning the exact POSIX/Bash exit status (`0..=255`).
pub async fn run_headless(opts: HeadlessOptions) -> u8 {
    let (is_cmd_string, from_stdin) = match &opts.mode {
        HeadlessMode::Command { .. } => (true, false),
        HeadlessMode::Script { .. } => (false, false),
        HeadlessMode::Stdin => (false, true),
    };

    if let HeadlessMode::Script { ref path } = opts.mode
        && !path.exists()
    {
        eprintln!("nvsh: {}: No such file or directory", path.display());
        return 127;
    }

    let profile = if opts.shell.login && !opts.shell.no_profile {
        ProfileLoadBehavior::LoadDefault
    } else {
        ProfileLoadBehavior::Skip
    };

    let shell_name = opts
        .shell
        .shell_name
        .clone()
        .or_else(|| Some("nvsh".to_string()));
    let posix = opts.shell.effective_posix();

    let builder = Shell::builder()
        .interactive(opts.shell.force_interactive)
        .login(opts.shell.login)
        .profile(profile)
        .rc(RcLoadBehavior::Skip)
        .posix(posix)
        .sh_mode(opts.shell.sh_mode)
        .command_string_mode(is_cmd_string)
        .read_commands_from_stdin(from_stdin)
        .maybe_shell_name(shell_name)
        .shell_args(opts.shell.shell_args.clone());

    let built = if opts.shell.sh_mode {
        builder.builtins(posix_sh_builtins()).build().await
    } else {
        builder
            .default_builtins(BuiltinSet::BashMode)
            .build()
            .await
    };

    let mut shell = match built {
        Ok(shell) => shell,
        Err(err) => {
            eprintln!("nvsh: failed to initialize shell: {err}");
            return 1;
        }
    };

    apply_runtime_options(&mut shell, &opts.shell);

    if opts.shell.force_interactive
        && shell.options().posix_mode
        && !opts.shell.no_rc
        && let Some(env_path) = resolve_posix_env_path(&shell)
        && env_path.exists()
    {
        let mut params = shell.default_exec_params();
        params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;
        if let Err(err) = shell
            .source_script(&env_path, std::iter::empty::<String>(), &params)
            .await
        {
            eprintln!("nvsh: {err}");
        }
    }

    let result = match opts.mode {
        HeadlessMode::Command { command } => shell.run_dash_c_command(command).await,
        HeadlessMode::Script { path } => {
            shell
                .run_script(&path, opts.shell.shell_args.clone().into_iter())
                .await
        }
        HeadlessMode::Stdin => run_stdin_stream(&mut shell).await,
    };

    match result {
        Ok(res) => u8::from(res.exit_code),
        Err(err) => {
            eprintln!("nvsh: {err}");
            u8::from(ExecutionExitCode::from(&err))
        }
    }
}

fn read_unbuffered_line(fd: RawFd, out: &mut String) -> io::Result<usize> {
    let mut bytes = Vec::new();
    let mut byte = 0u8;
    loop {
        let rc = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            break;
        }
        bytes.push(byte);
        if byte == b'\n' {
            break;
        }
    }
    let count = bytes.len();
    out.clear();
    out.push_str(&String::from_utf8_lossy(&bytes));
    Ok(count)
}

async fn run_stdin_stream(
    shell: &mut Shell<DefaultShellExtensions>,
) -> Result<ExecutionResult, brush_core::Error> {
    let params = shell.default_exec_params();
    let source = SourceInfo::from("stdin");
    let mut pending = String::new();
    let mut line = String::new();
    let mut last_result = ExecutionResult::success();

    loop {
        line.clear();
        let n = read_unbuffered_line(libc::STDIN_FILENO, &mut line)?;
        if n == 0 {
            if !pending.trim().is_empty() {
                let chunk = std::mem::take(&mut pending);
                match shell.run_string(chunk, &source, &params).await {
                    Ok(res) => last_result = res,
                    Err(err) => {
                        if shell.options().interactive && !err.is_fatal() {
                            eprintln!("nvsh: {err}");
                            let code = ExecutionExitCode::from(&err);
                            last_result = ExecutionResult::from(code);
                            shell.set_last_exit_status(u8::from(code));
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
            break;
        }

        pending.push_str(&line);
        if !is_command_complete(&pending, &shell.parser_options()) {
            continue;
        }

        let chunk = std::mem::take(&mut pending);
        let chunk_lines = chunk.bytes().filter(|&b| b == b'\n').count().max(1);
        if chunk.trim().is_empty() {
            shell.increment_interactive_line_offset(chunk_lines);
            continue;
        }

        match shell.run_string(chunk, &source, &params).await {
            Ok(res) => {
                last_result = res;
                shell.increment_interactive_line_offset(chunk_lines);
                if last_result.is_exit() || shell.options().exit_after_one_command {
                    break;
                }
            }
            Err(err) => {
                if shell.options().interactive && !err.is_fatal() {
                    eprintln!("nvsh: {err}");
                    let code = ExecutionExitCode::from(&err);
                    last_result = ExecutionResult::from(code);
                    shell.set_last_exit_status(u8::from(code));
                    shell.increment_interactive_line_offset(chunk_lines);
                    continue;
                }
                return Err(err);
            }
        }
    }

    if let Some(handler) = shell.traps().get_handler(TrapSignal::Exit).cloned() {
        shell.traps_mut().remove_handlers(TrapSignal::Exit);
        let prev_status = u8::from(last_result.exit_code);
        shell.set_last_exit_status(prev_status);
        if let Ok(trap_res) = shell
            .run_string(handler.command, &handler.source_info, &params)
            .await
            && trap_res.is_exit()
        {
            last_result.exit_code = trap_res.exit_code;
        }
    }

    Ok(last_result)
}
