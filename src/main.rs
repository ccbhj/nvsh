use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::DisableMouseCapture;
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, size,
};

use nvsh::app::{AppConfig, run_app};
use nvsh::cli::{CliExit, HELP_TEXT, LaunchMode, classify_launch, parse_cli};
use nvsh::shell::headless::run_headless;
use nvsh::types::TermSize;

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enable terminal raw mode")?;
        let mut stdout = std::io::stdout();
        execute!(stdout, EnterAlternateScreen).context("enter alternate screen")?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let mut stdout = std::io::stdout();
    let _ = execute!(
        stdout,
        DisableMouseCapture,
        SetCursorStyle::DefaultUserShape,
        Show,
        LeaveAlternateScreen
    );
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}

fn default_history_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("nvsh")
            .join("history.jsonl")
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let parsed = match parse_cli(&argv) {
        Ok(parsed) => parsed,
        Err(CliExit::Help) => {
            print!("{HELP_TEXT}");
            return ExitCode::SUCCESS;
        }
        Err(CliExit::Version) => {
            println!("nvsh {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(CliExit::Error(code, msg)) => {
            eprintln!("{msg}");
            return ExitCode::from(code);
        }
    };
    let stdin_is_tty = std::io::stdin().is_terminal();

    match classify_launch(parsed, stdin_is_tty) {
        LaunchMode::Headless(opts) => {
            let code = run_headless(opts).await;
            ExitCode::from(code)
        }
        LaunchMode::Interactive {
            use_user_nvim,
            init_lua_override,
            shell,
        } => {
            let default_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                default_hook(info);
            }));

            let (cols, rows) = size().unwrap_or((80, 24));
            let initial_cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".to_string());

            let _guard = match TerminalGuard::enter() {
                Ok(g) => g,
                Err(err) => {
                    eprintln!("nvsh: {err:#}");
                    return ExitCode::from(1);
                }
            };

            match run_app(AppConfig {
                use_user_nvim,
                init_lua_override,
                no_rc: shell.no_rc,
                shell_options: shell,
                initial_size: TermSize {
                    rows: rows.max(1),
                    cols: cols.max(1),
                },
                initial_cwd,
                history_path: default_history_path(),
            })
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    drop(_guard);
                    eprintln!("nvsh: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
