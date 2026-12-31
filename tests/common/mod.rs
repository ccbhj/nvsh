#![allow(dead_code)]

use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use rmpv::Value;
use tokio::time::{Instant, timeout};

use nvsh::app::{AppConfig, AppMode, AppRuntime};
use nvsh::types::{SessionId, SessionLifecycle, TermSize};

/// Shared integration test harness driving the real production `AppRuntime`.
pub struct DomainHarness {
    pub rt: AppRuntime,
}

impl DomainHarness {
    pub async fn start() -> Self {
        Self::start_with_options(None, None).await
    }

    pub async fn start_with_history(history_path: PathBuf) -> Self {
        Self::start_with_options(None, Some(history_path)).await
    }

    pub async fn start_with_options(
        initial_cwd: Option<String>,
        history_path: Option<PathBuf>,
    ) -> Self {
        let cwd = initial_cwd.unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        });
        let rt = AppRuntime::start(AppConfig {
            use_user_nvim: false,
            init_lua_override: None,
            no_rc: false,
            shell_options: nvsh::shell::posix::ShellInitOptions::default(),
            initial_size: TermSize { rows: 24, cols: 80 },
            initial_cwd: cwd,
            history_path,
        })
        .await
        .expect("start AppRuntime");

        let mut h = Self { rt };
        h.pump_until(Duration::from_secs(4), |rt| {
            !rt.sessions.is_empty() && rt.active_session_id.is_some()
        })
        .await
        .expect("initial Session Buffer created");
        // Drain initial prompt redraws cleanly.
        h.pump_for(Duration::from_millis(80)).await;
        h
    }

    /// Pump both Neovim RPC and ShellEngine events for a fixed window.
    pub async fn pump_for(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline && !self.rt.should_quit {
            let rem = deadline.saturating_duration_since(Instant::now());
            let step_timeout = rem.min(Duration::from_millis(25));
            let _ = timeout(step_timeout, self.pump_one()).await;
        }
    }

    /// Pump events until `pred(&self.rt)` returns true or `max_wait` expires.
    pub async fn pump_until<F>(&mut self, max_wait: Duration, mut pred: F) -> Result<(), String>
    where
        F: FnMut(&AppRuntime) -> bool,
    {
        let deadline = Instant::now() + max_wait;
        while Instant::now() < deadline {
            if pred(&self.rt) {
                return Ok(());
            }
            if self.rt.should_quit {
                return Err("AppRuntime exited before predicate became true".to_string());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            let step_timeout = rem.min(Duration::from_millis(25));
            let _ = timeout(step_timeout, self.pump_one()).await;
        }
        if pred(&self.rt) {
            Ok(())
        } else {
            Err(format!(
                "timed out after {max_wait:?} (mode={:?}, active={:?})",
                self.rt.mode, self.rt.active_session_id
            ))
        }
    }

    async fn pump_one(&mut self) {
        tokio::select! {
            maybe_nvim = self.rt.nvim.recv_event() => {
                if let Some(first) = maybe_nvim {
                    let mut batch = vec![first];
                    while let Ok(more) = self.rt.nvim.try_recv_event() {
                        batch.push(more);
                    }
                    self.rt.handle_nvim_batch(batch).await;
                } else {
                    self.rt.should_quit = true;
                }
            }
            maybe_shell = self.rt.shell_event_rx.recv() => {
                if let Some(ev) = maybe_shell {
                    self.rt.handle_shell_event(ev).await;
                }
            }
        }
    }

    /// Send raw Neovim key notation (`<Esc>`, `<CR>`, `<C-v>`, etc.) directly to Neovim.
    pub async fn input(&mut self, keys: &str) {
        self.rt.nvim.input(keys).await.expect("nvim input");
    }

    /// Route a `crossterm::event::KeyEvent` through production `AppRuntime::handle_key`.
    pub async fn send_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let ev = KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        self.rt.handle_key(ev).await;
    }

    /// Send ASCII text as individual keystrokes through `AppRuntime::handle_key`.
    pub async fn send_text_keys(&mut self, text: &str) {
        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                self.send_key(KeyCode::Enter, KeyModifiers::NONE).await;
            } else {
                self.send_key(KeyCode::Char(ch), KeyModifiers::NONE).await;
            }
        }
    }

    /// Execute a command in the currently focused Session Buffer (assumes Insert mode) and wait until Idle.
    pub async fn run_command(&mut self, cmd: &str) {
        let sid = self
            .rt
            .active_session_id
            .expect("must have active session to run command");
        // Ensure Lua has finished applying any prior finish_command before typing.
        let idle_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < idle_deadline {
            let is_idle = self
                .eval_lua(&format!(
                    "local s = _G.nvsh and _G.nvsh.get_session({sid}); return s == nil or s.lifecycle == 'idle'"
                ))
                .await
                .as_bool()
                == Some(true);
            if is_idle {
                break;
            }
            self.pump_for(Duration::from_millis(15)).await;
        }
        if self.eval_lua("return vim.fn.mode()").await.as_str() != Some("i") {
            self.input("i").await;
            let ins_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < ins_deadline {
                if self.eval_lua("return vim.fn.mode()").await.as_str() == Some("i") {
                    break;
                }
                self.pump_for(Duration::from_millis(15)).await;
            }
        }

        let prev_hist_len = self.rt.history.entries().len();
        let escaped = cmd.replace('<', "<lt>");
        self.input(&format!("{escaped}<CR>")).await;
        // Wait until the command is observed as Running OR already finished (fast builtins).
        self.pump_until(Duration::from_secs(6), |rt| {
            rt.sessions
                .get(sid)
                .is_some_and(|h| h.lifecycle == SessionLifecycle::Running)
                || rt.history.entries().len() > prev_hist_len
                || rt.history.entries().last().map(|s| s.as_str()) == Some(cmd)
        })
        .await
        .expect("command submitted");
        self.pump_until(Duration::from_secs(6), |rt| {
            rt.sessions
                .get(sid)
                .is_none_or(|h| h.lifecycle == SessionLifecycle::Idle)
                && rt.mode == AppMode::Nvim
        })
        .await
        .expect("command finished and returned to Idle");
        // Wait until Lua confirms idle after finish_command redraw & prompt focus.
        let lua_idle_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < lua_idle_deadline {
            let is_idle = self
                .eval_lua(&format!(
                    "local s = _G.nvsh and _G.nvsh.get_session({sid}); return s == nil or s.lifecycle == 'idle'"
                ))
                .await
                .as_bool()
                == Some(true);
            if is_idle {
                break;
            }
            self.pump_for(Duration::from_millis(15)).await;
        }
        self.pump_for(Duration::from_millis(20)).await;
    }

    pub async fn eval_lua(&mut self, code: &str) -> Value {
        // Pump any pending RPC messages before/during eval.
        self.pump_for(Duration::from_millis(20)).await;
        self.rt
            .nvim
            .exec_lua(code, vec![])
            .await
            .expect("exec_lua")
    }

    pub async fn current_buf(&mut self) -> SessionId {
        self.eval_lua("return vim.api.nvim_get_current_buf()")
            .await
            .as_u64()
            .expect("buf id")
    }

    pub async fn buf_lines(&mut self, buf_id: SessionId) -> Vec<String> {
        let code = format!("return vim.api.nvim_buf_get_lines({buf_id}, 0, -1, false)");
        let val = self.eval_lua(&code).await;
        val.as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    pub async fn current_lines(&mut self) -> Vec<String> {
        let buf = self.current_buf().await;
        self.buf_lines(buf).await
    }

    pub async fn shutdown(self) {
        self.rt.shutdown().await;
    }
}
