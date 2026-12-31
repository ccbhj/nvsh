use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use rmpv::Value;
use tokio::sync::{mpsc, oneshot};

use crate::nvim::grid::GridState;
use crate::nvim::keys::key_event_to_nvim;
use crate::nvim::{NvimClient, NvimConfig, NvimIncoming};
use crate::render::{TerminalRenderer, encode_osc52};
use crate::session::{HistoryStore, SessionManager};
use crate::shell::posix::ShellInitOptions;
use crate::shell::pty::{MouseTrackingMode, PassthroughGrid};
use crate::types::{SessionId, SessionLifecycle, ShellEvent, ShellRequest, TermSize};

/// Active UI rendering and input routing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Nvim,
    Passthrough(SessionId),
}

const PASSTHROUGH_ESCAPE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassthroughEscapeState {
    Idle,
    PendingCtrlBackslash(tokio::time::Instant),
}

/// Top-level runtime options passed from CLI or tests.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub use_user_nvim: bool,
    pub init_lua_override: Option<String>,
    pub no_rc: bool,
    pub shell_options: ShellInitOptions,
    pub initial_size: TermSize,
    pub initial_cwd: String,
    pub history_path: Option<PathBuf>,
}

/// Encode a `crossterm` mouse event into SGR (1006) or legacy X10 PTY bytes according to `mode`.
pub fn mouse_event_to_pty_bytes(event: MouseEvent, mode: MouseTrackingMode) -> Option<Vec<u8>> {
    if !mode.is_enabled() {
        return None;
    }
    let btn_bits = |b: MouseButton| -> u8 {
        match b {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        }
    };
    let (code, is_release) = match event.kind {
        MouseEventKind::Down(b) => (btn_bits(b), false),
        MouseEventKind::Up(b) => (btn_bits(b), true),
        MouseEventKind::Drag(b) if mode.drag || mode.motion => (btn_bits(b) | 32, false),
        MouseEventKind::Moved if mode.motion => (35, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
        _ => return None,
    };
    let mut mod_code = code;
    if event.modifiers.contains(KeyModifiers::SHIFT) {
        mod_code |= 4;
    }
    if event.modifiers.contains(KeyModifiers::ALT) {
        mod_code |= 8;
    }
    if event.modifiers.contains(KeyModifiers::CONTROL) {
        mod_code |= 16;
    }
    let col1 = event.column.saturating_add(1);
    let row1 = event.row.saturating_add(1);
    if mode.sgr {
        let suffix = if is_release { 'm' } else { 'M' };
        Some(format!("\x1b[<{mod_code};{col1};{row1}{suffix}").into_bytes())
    } else {
        let cb = if is_release { 3 } else { mod_code }.saturating_add(32);
        let cx = col1.min(223).saturating_add(32) as u8;
        let cy = row1.min(223).saturating_add(32) as u8;
        Some(vec![0x1b, b'[', b'M', cb, cx, cy])
    }
}

/// Encode a `crossterm` key event into raw VT/ANSI bytes for a child PTY.
pub fn key_event_to_pty_bytes(event: KeyEvent) -> Option<Vec<u8>> {
    if event.kind == KeyEventKind::Release {
        return None;
    }

    let mods = event.modifiers;
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let alt = mods.contains(KeyModifiers::ALT);

    let mut bytes = match event.code {
        KeyCode::Char(c) => {
            if ctrl {
                let ctrl_byte = match c {
                    '@' | ' ' => Some(0x00),
                    'a'..='z' => Some((c as u8) - b'a' + 1),
                    'A'..='Z' => Some((c as u8) - b'A' + 1),
                    '[' => Some(0x1b),
                    '\\' => Some(0x1c),
                    ']' => Some(0x1d),
                    '^' => Some(0x1e),
                    '_' | '/' => Some(0x1f),
                    _ => None,
                };
                if let Some(b) = ctrl_byte {
                    vec![b]
                } else {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf).as_bytes().to_vec()
                }
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::F(1) => b"\x1bOP".to_vec(),
        KeyCode::F(2) => b"\x1bOQ".to_vec(),
        KeyCode::F(3) => b"\x1bOR".to_vec(),
        KeyCode::F(4) => b"\x1bOS".to_vec(),
        KeyCode::F(5) => b"\x1b[15~".to_vec(),
        KeyCode::F(6) => b"\x1b[17~".to_vec(),
        KeyCode::F(7) => b"\x1b[18~".to_vec(),
        KeyCode::F(8) => b"\x1b[19~".to_vec(),
        KeyCode::F(9) => b"\x1b[20~".to_vec(),
        KeyCode::F(10) => b"\x1b[21~".to_vec(),
        KeyCode::F(11) => b"\x1b[23~".to_vec(),
        KeyCode::F(12) => b"\x1b[24~".to_vec(),
        _ => return None,
    };

    if alt {
        bytes.insert(0, 0x1b);
    }

    Some(bytes)
}

/// Core multi-session coordinator shared by the interactive binary and integration tests.
pub struct AppRuntime {
    pub nvim: NvimClient,
    pub grid: GridState,
    pub sessions: SessionManager,
    pub history: HistoryStore,
    pub shell_event_rx: mpsc::UnboundedReceiver<ShellEvent>,
    pub mode: AppMode,
    pub active_session_id: Option<SessionId>,
    escape_state: PassthroughEscapeState,
    passthrough_needs_full: bool,
    pub size: TermSize,
    pub should_quit: bool,
    pub no_rc: bool,
}

/// Render hint returned after processing an event batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderAction {
    None,
    Nvim,
    NvimFull,
    Passthrough(SessionId),
    PassthroughFull(SessionId),
}

impl AppRuntime {
    pub async fn start(config: AppConfig) -> Result<Self> {
        let (shell_event_tx, shell_event_rx) = mpsc::unbounded_channel::<ShellEvent>();
        let history = HistoryStore::new(config.history_path);
        let sessions = SessionManager::new_with_options(
            config.initial_size,
            shell_event_tx,
            history.clone(),
            config.shell_options,
        );

        let nvim = NvimClient::spawn(NvimConfig {
            use_user_nvim: config.use_user_nvim,
            init_lua_override: config.init_lua_override,
            initial_size: config.initial_size,
            initial_cwd: config.initial_cwd,
        })
        .await
        .context("spawn embedded neovim")?;

        Ok(Self {
            nvim,
            grid: GridState::new(),
            sessions,
            history,
            shell_event_rx,
            mode: AppMode::Nvim,
            active_session_id: None,
            escape_state: PassthroughEscapeState::Idle,
            passthrough_needs_full: false,
            size: config.initial_size,
            should_quit: false,
            no_rc: config.no_rc,
        })
    }

    /// Borrow the latest passthrough frame for `session_id`, if present.
    pub fn latest_passthrough_frame(&mut self, session_id: SessionId) -> Option<PassthroughGrid> {
        self.sessions
            .get_mut(session_id)
            .map(|h| h.passthrough_rx.borrow_and_update().clone())
    }

    /// Return the deadline by which a pending `<C-\>` chord must auto-flush `0x1c` to the child PTY.
    pub fn escape_chord_deadline(&self) -> Option<tokio::time::Instant> {
        match (self.mode, self.escape_state) {
            (AppMode::Passthrough(_), PassthroughEscapeState::PendingCtrlBackslash(deadline)) => {
                Some(deadline)
            }
            _ => None,
        }
    }

    /// Flush a timed-out `<C-\>` escape prefix as raw `0x1c` to the passthrough child PTY.
    pub fn flush_expired_escape_chord(&mut self) -> RenderAction {
        let Some(deadline) = self.escape_chord_deadline() else {
            return RenderAction::None;
        };
        if tokio::time::Instant::now() < deadline {
            return RenderAction::None;
        }
        self.escape_state = PassthroughEscapeState::Idle;
        if let AppMode::Passthrough(sid) = self.mode
            && let Some(handle) = self.sessions.get(sid)
        {
            let _ = handle.pty_control.write_input(&[0x1c]);
        }
        RenderAction::None
    }

    /// Handle a terminal resize event.
    pub async fn handle_resize(&mut self, cols: u16, rows: u16) -> RenderAction {
        self.size = TermSize {
            rows: rows.max(1),
            cols: cols.max(1),
        };
        let _ = self.nvim.resize(self.size).await;
        self.sessions.resize_all(self.size);
        match self.mode {
            AppMode::Nvim => RenderAction::NvimFull,
            AppMode::Passthrough(sid) => RenderAction::PassthroughFull(sid),
        }
    }

    /// Route a key event according to `AppMode` and the active session's lifecycle.
    pub async fn handle_key(&mut self, key: KeyEvent) -> RenderAction {
        if key.kind == KeyEventKind::Release {
            return RenderAction::None;
        }
        self.flush_expired_escape_chord();

        match self.mode {
            AppMode::Nvim => {
                let no_alt = !key.modifiers.contains(KeyModifiers::ALT);
                let is_ctrl_c = no_alt
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'));
                let is_ctrl_z = no_alt
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('z') | KeyCode::Char('Z'));
                if (is_ctrl_c || is_ctrl_z)
                    && let Some(sid) = self.active_session_id
                    && let Some(handle) = self.sessions.get(sid)
                    && handle.lifecycle == SessionLifecycle::Running
                {
                    if is_ctrl_c {
                        if let Some(cmd_id) = handle.running_cmd_id {
                            handle.output_credits.mark_interrupted(cmd_id);
                        }
                        handle.pty_control.send_sigint();
                    } else {
                        handle.pty_control.send_sigtstp();
                    }
                    return RenderAction::None;
                }
                if let Some(notation) = key_event_to_nvim(key) {
                    let _ = self.nvim.input(&notation).await;
                }
                RenderAction::None
            }
            AppMode::Passthrough(sid) => {
                let no_alt = !key.modifiers.contains(KeyModifiers::ALT);
                let is_ctrl_bslash = no_alt
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.code == KeyCode::Char('\\');
                let is_ctrl_n = no_alt
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N'));

                match self.escape_state {
                    PassthroughEscapeState::Idle => {
                        if is_ctrl_bslash {
                            self.escape_state = PassthroughEscapeState::PendingCtrlBackslash(
                                tokio::time::Instant::now() + PASSTHROUGH_ESCAPE_TIMEOUT,
                            );
                        } else if let Some(bytes) = key_event_to_pty_bytes(key)
                            && let Some(handle) = self.sessions.get(sid)
                        {
                            let _ = handle.pty_control.write_input(&bytes);
                        }
                        RenderAction::None
                    }
                    PassthroughEscapeState::PendingCtrlBackslash(_) => {
                        self.escape_state = PassthroughEscapeState::Idle;
                        if is_ctrl_n {
                            self.passthrough_needs_full = false;
                            if let Some(handle) = self.sessions.get_mut(sid) {
                                handle.pty_control.set_manual_passthrough(false);
                                if handle.pty_control.is_tui_passthrough() {
                                    let lines = handle.passthrough_rx.borrow_and_update().to_lines();
                                    let _ = self.nvim.insert_snapshot(sid, &lines).await;
                                }
                            }
                            self.mode = AppMode::Nvim;
                            let _ = self.nvim.emit_passthrough_event(sid, false).await;
                            let _ = self.nvim.input("<Esc>").await;
                            RenderAction::NvimFull
                        } else {
                            let mut bytes = vec![0x1c];
                            if let Some(next) = key_event_to_pty_bytes(key) {
                                bytes.extend(next);
                            }
                            if let Some(handle) = self.sessions.get(sid) {
                                let _ = handle.pty_control.write_input(&bytes);
                            }
                            RenderAction::None
                        }
                    }
                }
            }
        }
    }

    /// Process a batch of incoming Neovim RPC events.
    pub async fn handle_nvim_batch(&mut self, batch: Vec<NvimIncoming>) -> RenderAction {
        let mut action = RenderAction::None;

        for ev in batch {
            match ev {
                NvimIncoming::Redraw(events) => {
                    if self.grid.apply_redraw(&events)
                        && self.mode == AppMode::Nvim
                        && action == RenderAction::None
                    {
                        action = RenderAction::Nvim;
                    }
                }
                NvimIncoming::TransparentBg(transparent) => {
                    if self.grid.set_transparent_bg(transparent) && self.mode == AppMode::Nvim {
                        action = RenderAction::NvimFull;
                    }
                }
                NvimIncoming::SessionCreated {
                    session_id,
                    cwd,
                    rc_files,
                } => {
                    let initial = (!cwd.is_empty()).then_some(cwd);
                    let effective_rc = if self.no_rc { Vec::new() } else { rc_files };
                    let _ = self
                        .sessions
                        .create_session(session_id, initial, effective_rc)
                        .await;
                    if self.active_session_id.is_none() {
                        self.active_session_id = Some(session_id);
                    }
                    self.sessions.sync_background_credits(self.active_session_id);
                }
                NvimIncoming::SessionDestroyed { session_id } => {
                    if self.mode == AppMode::Passthrough(session_id) {
                        if let Some(handle) = self.sessions.get(session_id) {
                            handle.pty_control.set_manual_passthrough(false);
                        }
                        self.mode = AppMode::Nvim;
                        self.escape_state = PassthroughEscapeState::Idle;
                        self.passthrough_needs_full = false;
                        action = RenderAction::NvimFull;
                    }
                    if self.active_session_id == Some(session_id) {
                        self.active_session_id = None;
                    }
                    self.sessions.destroy_session(session_id).await;
                    self.sessions.sync_background_credits(self.active_session_id);
                }
                NvimIncoming::ActiveSessionChanged { session_id } => {
                    self.active_session_id =
                        session_id.filter(|id| self.sessions.get(*id).is_some());
                    self.sessions.sync_background_credits(self.active_session_id);
                    if let AppMode::Passthrough(pt_sid) = self.mode
                        && self.active_session_id != Some(pt_sid)
                    {
                        if let Some(handle) = self.sessions.get(pt_sid) {
                            handle.pty_control.set_manual_passthrough(false);
                        }
                        self.mode = AppMode::Nvim;
                        self.escape_state = PassthroughEscapeState::Idle;
                        self.passthrough_needs_full = false;
                        let _ = self.nvim.emit_passthrough_event(pt_sid, false).await;
                        action = RenderAction::NvimFull;
                    }
                }
                NvimIncoming::CheckComplete {
                    session_id,
                    command,
                    msgid,
                } => {
                    let complete = if let Some(handle) = self.sessions.get(session_id) {
                        let (tx, rx) = oneshot::channel();
                        if handle
                            .req_tx
                            .send(ShellRequest::CheckComplete { command, reply: tx })
                            .is_ok()
                        {
                            rx.await.unwrap_or(true)
                        } else {
                            true
                        }
                    } else {
                        true
                    };
                    let _ = self
                        .nvim
                        .send_response(msgid, Ok(Value::from(complete)))
                        .await;
                }
                NvimIncoming::HistoryStep {
                    session_id,
                    delta,
                    current,
                    msgid,
                } => {
                    let entry = self.history.step(session_id, delta, &current);
                    let _ = self.nvim.send_response(msgid, Ok(Value::from(entry))).await;
                }
                NvimIncoming::HistoryList { msgid } => {
                    let arr = Value::Array(
                        self.history
                            .entries()
                            .iter()
                            .map(|s| Value::from(s.as_str()))
                            .collect(),
                    );
                    let _ = self.nvim.send_response(msgid, Ok(arr)).await;
                }
                NvimIncoming::HistorySync { entries } => {
                    self.history.replace_all(entries);
                }
                NvimIncoming::SubmitCommand {
                    session_id,
                    cmd_id,
                    command,
                    stdin_input,
                } => {
                    if self.sessions.get(session_id).is_none() {
                        let _ = self
                            .sessions
                            .create_session(session_id, None, Vec::new())
                            .await;
                    }
                    self.history.push(session_id, command.clone());
                    if let Some(handle) = self.sessions.get_mut(session_id) {
                        handle.lifecycle = SessionLifecycle::Running;
                        handle.running_cmd_id = Some(cmd_id);
                        let _ = handle.req_tx.send(ShellRequest::Execute {
                            cmd_id,
                            command,
                            stdin_input,
                        });
                    }
                }
                NvimIncoming::RequestPassthrough { session_id } => {
                    if self.active_session_id == Some(session_id)
                        && let Some(handle) = self.sessions.get(session_id)
                        && handle.lifecycle == SessionLifecycle::Running
                    {
                        handle.output_credits.clear_passthrough_redraw();
                        handle.pty_control.set_manual_passthrough(true);
                        self.mode = AppMode::Passthrough(session_id);
                        self.escape_state = PassthroughEscapeState::Idle;
                        self.passthrough_needs_full = false;
                        let _ = self.nvim.emit_passthrough_event(session_id, true).await;
                        action = RenderAction::PassthroughFull(session_id);
                    }
                }
                NvimIncoming::HostCwdChanged { session_id, cwd } => {
                    if let Some(handle) = self.sessions.get_mut(session_id) {
                        handle.cwd = cwd.clone();
                        let _ = handle.req_tx.send(ShellRequest::SetCwd { cwd });
                    }
                }
                NvimIncoming::ClearBuffer { .. } => {}
                NvimIncoming::LspRequest {
                    session_id,
                    req_id,
                    request,
                } => {
                    let forwarded = self
                        .sessions
                        .get(session_id)
                        .filter(|h| h.lifecycle == SessionLifecycle::Idle)
                        .is_some_and(|h| {
                            h.req_tx
                                .send(ShellRequest::Lsp {
                                    req_id,
                                    request: request.clone(),
                                })
                                .is_ok()
                        });
                    if !forwarded {
                        let empty = crate::shell::lsp::empty_response(&request);
                        let _ = self.nvim.send_lsp_response(session_id, req_id, &empty).await;
                    }
                }
                NvimIncoming::QuitRequested | NvimIncoming::Exited => {
                    self.should_quit = true;
                    break;
                }
            }
        }

        action
    }

    /// Forward a host mouse event into the active Passthrough PTY when it requested mouse tracking.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if let AppMode::Passthrough(sid) = self.mode
            && let Some(handle) = self.sessions.get(sid)
            && let Some(bytes) = mouse_event_to_pty_bytes(mouse, handle.pty_control.mouse_tracking())
        {
            let _ = handle.pty_control.write_input(&bytes);
        }
    }

    /// Return whether the host terminal should currently capture mouse events.
    pub fn wants_mouse_capture(&self) -> bool {
        matches!(self.mode, AppMode::Passthrough(sid) if self
            .sessions
            .get(sid)
            .is_some_and(|h| h.pty_control.mouse_tracking().is_enabled()))
    }

    /// Process a single shell engine event.
    pub async fn handle_shell_event(&mut self, ev: ShellEvent) -> RenderAction {
        match ev {
            ShellEvent::OutputLines {
                session_id,
                cmd_id,
                lines,
                rewind_lines,
                credit,
            } => {
                if self
                    .sessions
                    .get(session_id)
                    .is_some_and(|h| h.output_credits.is_interrupted(cmd_id))
                {
                    drop(credit);
                    return RenderAction::None;
                }
                let _ = self
                    .nvim
                    .append_output_paced(session_id, cmd_id, &lines, rewind_lines, credit)
                    .await;
                RenderAction::None
            }
            ShellEvent::ClipboardWrite { .. } => RenderAction::None,
            ShellEvent::RcOutput {
                session_id,
                label,
                lines,
            } => {
                let _ = self.nvim.insert_rc_output(session_id, &label, &lines).await;
                RenderAction::None
            }
            ShellEvent::ViewportClear { session_id } => {
                let _ = self.nvim.viewport_clear(session_id).await;
                RenderAction::None
            }
            ShellEvent::Backgrounded { session_id, cmd_id } => {
                let _ = self.nvim.mark_backgrounded(session_id, cmd_id).await;
                RenderAction::None
            }
            ShellEvent::CwdChanged { session_id, cwd } => {
                if let Some(handle) = self.sessions.get_mut(session_id) {
                    handle.cwd = cwd.clone();
                }
                let _ = self.nvim.set_session_cwd(session_id, &cwd).await;
                RenderAction::None
            }
            ShellEvent::PromptUpdated { session_id, prompt } => {
                let _ = self.nvim.set_prompt(session_id, prompt.as_ref()).await;
                RenderAction::None
            }
            ShellEvent::EnterPassthrough { session_id } => {
                // Only take over screen if this session currently has focus.
                if self.active_session_id == Some(session_id) {
                    self.mode = AppMode::Passthrough(session_id);
                    self.escape_state = PassthroughEscapeState::Idle;
                    self.passthrough_needs_full = false;
                    let _ = self.nvim.emit_passthrough_event(session_id, true).await;
                    RenderAction::PassthroughFull(session_id)
                } else {
                    RenderAction::None
                }
            }
            ShellEvent::PassthroughRedraw { session_id } => {
                if let Some(handle) = self.sessions.get(session_id) {
                    handle.output_credits.clear_passthrough_redraw();
                }
                if self.mode == AppMode::Passthrough(session_id) {
                    if std::mem::take(&mut self.passthrough_needs_full) {
                        RenderAction::PassthroughFull(session_id)
                    } else {
                        RenderAction::Passthrough(session_id)
                    }
                } else {
                    RenderAction::None
                }
            }
            ShellEvent::LeavePassthrough { session_id } => {
                if self.mode == AppMode::Passthrough(session_id) {
                    if let Some(handle) = self.sessions.get(session_id) {
                        handle.pty_control.set_manual_passthrough(false);
                    }
                    self.mode = AppMode::Nvim;
                    self.escape_state = PassthroughEscapeState::Idle;
                    self.passthrough_needs_full = false;
                    let _ = self.nvim.emit_passthrough_event(session_id, false).await;
                    RenderAction::NvimFull
                } else {
                    RenderAction::None
                }
            }
            ShellEvent::Finished {
                session_id,
                cmd_id,
                exit_code,
                duration_ms,
                cwd,
                exited_shell,
            } => {
                if let Some(handle) = self.sessions.get_mut(session_id) {
                    handle.output_credits.clear_interrupted(cmd_id);
                    handle.pty_control.set_manual_passthrough(false);
                    if handle.running_cmd_id == Some(cmd_id) {
                        handle.lifecycle = SessionLifecycle::Idle;
                        handle.running_cmd_id = None;
                    }
                    handle.cwd = cwd.clone();
                }
                let leave_action = if self.mode == AppMode::Passthrough(session_id) {
                    self.mode = AppMode::Nvim;
                    self.escape_state = PassthroughEscapeState::Idle;
                    self.passthrough_needs_full = false;
                    let _ = self.nvim.emit_passthrough_event(session_id, false).await;
                    RenderAction::NvimFull
                } else {
                    RenderAction::None
                };
                let _ = self
                    .nvim
                    .finish_command(
                        session_id,
                        cmd_id,
                        exit_code,
                        duration_ms,
                        &cwd,
                        exited_shell,
                    )
                    .await;
                if exited_shell {
                    self.sessions.destroy_session(session_id).await;
                    if self.active_session_id == Some(session_id) {
                        self.active_session_id = None;
                    }
                }
                leave_action
            }
            ShellEvent::LspResponse {
                session_id,
                req_id,
                response,
            } => {
                let _ = self
                    .nvim
                    .send_lsp_response(session_id, req_id, &response)
                    .await;
                RenderAction::None
            }
        }
    }

    /// Gracefully shut down all sessions and the embedded Neovim process.
    pub async fn shutdown(mut self) {
        self.sessions.shutdown_all().await;
        drop(self.nvim);
    }
}

fn apply_render(
    runtime: &mut AppRuntime,
    renderer: &mut TerminalRenderer,
    out: &mut impl Write,
    action: RenderAction,
) {
    match action {
        RenderAction::None => {}
        RenderAction::Nvim => {
            if runtime.mode == AppMode::Nvim {
                let screen = runtime.grid.composite();
                let _ = renderer.render_nvim(out, &screen);
            }
        }
        RenderAction::NvimFull => {
            renderer.invalidate();
            let screen = runtime.grid.composite();
            let _ = renderer.render_nvim(out, &screen);
        }
        RenderAction::Passthrough(sid) => {
            if let Some(frame) = runtime.latest_passthrough_frame(sid) {
                let _ = renderer.render_passthrough(out, &frame);
            }
        }
        RenderAction::PassthroughFull(sid) => {
            renderer.invalidate();
            if let Some(frame) = runtime.latest_passthrough_frame(sid) {
                let _ = renderer.render_passthrough(out, &frame);
            }
        }
    }
}

/// Run the interactive `nvsh` coordinator loop until the user quits Neovim.
pub async fn run_app(config: AppConfig) -> Result<()> {
    let mut runtime = AppRuntime::start(config).await?;

    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    let stop_input = Arc::new(AtomicBool::new(false));
    let stop_input_flag = Arc::clone(&stop_input);
    std::thread::Builder::new()
        .name("crossterm-input".to_string())
        .spawn(move || {
            while !stop_input_flag.load(Ordering::Relaxed) {
                if event::poll(Duration::from_millis(50)).unwrap_or(false)
                    && let Ok(ev) = event::read()
                    && input_tx.send(ev).is_err()
                {
                    break;
                }
            }
        })
        .context("spawn terminal input thread")?;

    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut renderer = TerminalRenderer::new();
    let mut host_mouse_enabled = false;

    while !runtime.should_quit {
        let escape_deadline = runtime.escape_chord_deadline();
        tokio::select! {
            biased;
            _ = async {
                match escape_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let action = runtime.flush_expired_escape_chord();
                apply_render(&mut runtime, &mut renderer, &mut out, action);
            }
            maybe_input = input_rx.recv() => {
                let Some(ev) = maybe_input else { break; };
                let action = match ev {
                    Event::Resize(cols, rows) => runtime.handle_resize(cols, rows).await,
                    Event::Key(key) => runtime.handle_key(key).await,
                    Event::Mouse(mouse) => {
                        runtime.handle_mouse(mouse);
                        RenderAction::None
                    }
                    _ => RenderAction::None,
                };
                apply_render(&mut runtime, &mut renderer, &mut out, action);
            }
            maybe_nvim = runtime.nvim.recv_event() => {
                let Some(first) = maybe_nvim else { break; };
                let mut batch = vec![first];
                while let Ok(more) = runtime.nvim.try_recv_event() {
                    batch.push(more);
                }
                let action = runtime.handle_nvim_batch(batch).await;
                if runtime.should_quit {
                    break;
                }
                apply_render(&mut runtime, &mut renderer, &mut out, action);
            }
            maybe_shell = runtime.shell_event_rx.recv() => {
                let Some(ev) = maybe_shell else { break; };
                if let ShellEvent::ClipboardWrite { ref text, .. } = ev {
                    let seq = encode_osc52(text);
                    let _ = out.write_all(seq.as_bytes());
                    let _ = out.flush();
                }
                let action = runtime.handle_shell_event(ev).await;
                apply_render(&mut runtime, &mut renderer, &mut out, action);
            }
        }
        let want_mouse = runtime.wants_mouse_capture();
        if want_mouse != host_mouse_enabled {
            host_mouse_enabled = want_mouse;
            if want_mouse {
                let _ = execute!(out, EnableMouseCapture);
            } else {
                let _ = execute!(out, DisableMouseCapture);
            }
            let _ = out.flush();
        }
    }
    if host_mouse_enabled {
        let _ = execute!(out, DisableMouseCapture);
        let _ = out.flush();
    }

    stop_input.store(true, Ordering::Relaxed);
    runtime.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_passthrough_keys_to_pty_bytes() {
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some(b"a".to_vec())
        );
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(vec![0x03])
        );
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(vec![b'\r'])
        );
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            Some(vec![0x1b, b'x'])
        );
    }

    #[tokio::test]
    async fn app_runtime_gates_lsp_to_idle_sessions_without_mutating_protocol_state() {
        use crate::types::PromptLspRequest;
        use tokio::time::timeout;

        let mut runtime = AppRuntime::start(AppConfig {
            use_user_nvim: false,
            init_lua_override: None,
            no_rc: false,
            shell_options: ShellInitOptions::default(),
            initial_size: TermSize { rows: 24, cols: 80 },
            initial_cwd: std::env::current_dir()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            history_path: None,
        })
        .await
        .expect("start app runtime");

        // Wait for initial session creation.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while runtime.active_session_id.is_none() && tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) = timeout(Duration::from_millis(200), runtime.nvim.recv_event()).await
            {
                runtime.handle_nvim_batch(vec![ev]).await;
            }
        }
        let sid = runtime.active_session_id.expect("initial active session");

        // Stub `_G.nvsh_bridge.lsp_response` in embedded Neovim to capture Rust -> Lua payloads.
        runtime
            .nvim
            .exec_lua(
                r#"
                _G._captured_lsp = {}
                _G.nvsh_bridge.lsp_response = function(session_id, req_id, kind, payload)
                  table.insert(_G._captured_lsp, {
                    session_id = session_id,
                    req_id = req_id,
                    kind = kind,
                    payload = payload,
                  })
                end
                "#,
                vec![],
            )
            .await
            .expect("install lsp_response stub");

        // 1. Idle session: LSP request is forwarded to ShellEngine and response returns to Lua.
        let action = runtime
            .handle_nvim_batch(vec![NvimIncoming::LspRequest {
                session_id: sid,
                req_id: 1,
                request: PromptLspRequest::Complete {
                    text: "ech".to_string(),
                    line: 0,
                    col: 3,
                },
            }])
            .await;
        assert_eq!(action, RenderAction::None);
        assert_eq!(runtime.mode, AppMode::Nvim);
        assert_eq!(runtime.active_session_id, Some(sid));
        assert_eq!(
            runtime.sessions.get(sid).unwrap().lifecycle,
            SessionLifecycle::Idle
        );

        let shell_ev = timeout(Duration::from_secs(2), runtime.shell_event_rx.recv())
            .await
            .expect("expected ShellEvent::LspResponse")
            .unwrap();
        let shell_action = runtime.handle_shell_event(shell_ev).await;
        assert_eq!(shell_action, RenderAction::None);

        // 2. Running session: LSP request returns immediate empty response without mutating state.
        runtime
            .handle_nvim_batch(vec![NvimIncoming::SubmitCommand {
                session_id: sid,
                cmd_id: 10,
                command: "sleep 0.3".to_string(),
                stdin_input: None,
            }])
            .await;
        assert_eq!(
            runtime.sessions.get(sid).unwrap().lifecycle,
            SessionLifecycle::Running
        );

        let action = runtime
            .handle_nvim_batch(vec![NvimIncoming::LspRequest {
                session_id: sid,
                req_id: 2,
                request: PromptLspRequest::Complete {
                    text: "ech".to_string(),
                    line: 0,
                    col: 3,
                },
            }])
            .await;
        assert_eq!(action, RenderAction::None);
        assert_eq!(runtime.mode, AppMode::Nvim);
        assert_eq!(runtime.active_session_id, Some(sid));
        assert_eq!(
            runtime.sessions.get(sid).unwrap().lifecycle,
            SessionLifecycle::Running
        );

        // 3. Unknown session: returns immediate empty hover (nil payload).
        let action = runtime
            .handle_nvim_batch(vec![NvimIncoming::LspRequest {
                session_id: 999_999,
                req_id: 3,
                request: PromptLspRequest::Hover {
                    text: "cd".to_string(),
                    line: 0,
                    col: 1,
                },
            }])
            .await;
        assert_eq!(action, RenderAction::None);

        // Synchronize with Neovim and inspect captured responses.
        let captured = runtime
            .nvim
            .exec_lua(
                r#"
                local out = {}
                for _, r in ipairs(_G._captured_lsp) do
                  local count = type(r.payload) == "table" and #r.payload or -1
                  local has_echo = false
                  if type(r.payload) == "table" then
                    for _, item in ipairs(r.payload) do
                      if item.label == "echo" then
                        has_echo = true
                      end
                    end
                  end
                  table.insert(out, { r.session_id, r.req_id, r.kind, count, has_echo })
                end
                return out
                "#,
                vec![],
            )
            .await
            .expect("read captured lsp responses");
        let rows = captured.as_array().unwrap();
        assert_eq!(rows.len(), 3, "expected 3 responses, got {rows:?}");

        let r1 = rows[0].as_array().unwrap();
        assert_eq!(r1[0].as_u64(), Some(sid));
        assert_eq!(r1[1].as_u64(), Some(1));
        assert_eq!(r1[2].as_str(), Some("complete"));
        assert_eq!(r1[4].as_bool(), Some(true));

        let r2 = rows[1].as_array().unwrap();
        assert_eq!(r2[0].as_u64(), Some(sid));
        assert_eq!(r2[1].as_u64(), Some(2));
        assert_eq!(r2[2].as_str(), Some("complete"));
        assert_eq!(r2[3].as_i64(), Some(0));

        let r3 = rows[2].as_array().unwrap();
        assert_eq!(r3[0].as_u64(), Some(999_999));
        assert_eq!(r3[1].as_u64(), Some(3));
        assert_eq!(r3[2].as_str(), Some("hover"));
        assert_eq!(r3[3].as_i64(), Some(-1));

        runtime.shutdown().await;
    }

    #[test]
    fn encodes_mouse_events_for_sgr_and_x10_tracking_modes() {
        let sgr = MouseTrackingMode {
            click: true,
            drag: false,
            motion: false,
            sgr: true,
        };
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            mouse_event_to_pty_bytes(down, sgr).as_deref(),
            Some(b"\x1b[<0;5;3M".as_slice())
        );
        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        };
        assert_eq!(
            mouse_event_to_pty_bytes(up, sgr).as_deref(),
            Some(b"\x1b[<0;5;3m".as_slice())
        );
        let moved = MouseEvent {
            kind: MouseEventKind::Moved,
            ..down
        };
        assert!(mouse_event_to_pty_bytes(moved, sgr).is_none());
        assert!(mouse_event_to_pty_bytes(down, MouseTrackingMode::default()).is_none());

        let x10 = MouseTrackingMode {
            click: true,
            drag: false,
            motion: false,
            sgr: false,
        };
        assert_eq!(
            mouse_event_to_pty_bytes(down, x10).as_deref(),
            Some(b"\x1b[M\x20\x25\x23".as_slice())
        );
    }

    #[tokio::test]
    async fn passthrough_escape_chord_flushes_on_timeout() {
        let mut runtime = AppRuntime::start(AppConfig {
            use_user_nvim: false,
            init_lua_override: None,
            no_rc: true,
            shell_options: ShellInitOptions::default(),
            initial_size: TermSize { rows: 24, cols: 80 },
            initial_cwd: std::env::temp_dir().display().to_string(),
            history_path: None,
        })
        .await
        .expect("start runtime");

        let sid = runtime
            .sessions
            .session_ids()
            .into_iter()
            .next()
            .unwrap_or(1);
        runtime
            .handle_nvim_batch(vec![NvimIncoming::SessionCreated {
                session_id: sid,
                cwd: std::env::temp_dir().display().to_string(),
                rc_files: Vec::new(),
            }])
            .await;

        runtime.mode = AppMode::Passthrough(sid);
        assert!(runtime.escape_chord_deadline().is_none());

        runtime
            .handle_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL))
            .await;
        assert!(runtime.escape_chord_deadline().is_some());

        // Not expired yet: state stays PendingCtrlBackslash.
        assert_eq!(runtime.flush_expired_escape_chord(), RenderAction::None);
        assert!(runtime.escape_chord_deadline().is_some());

        // Force expiration and confirm deadline clears and state returns to Idle.
        runtime.escape_state = PassthroughEscapeState::PendingCtrlBackslash(
            tokio::time::Instant::now() - Duration::from_millis(1),
        );
        assert_eq!(runtime.flush_expired_escape_chord(), RenderAction::None);
        assert!(runtime.escape_chord_deadline().is_none());

        // #25: handle_key flushes an expired chord BEFORE interpreting the next key, so a late
        // `<C-n>` stays in Passthrough instead of exiting back to Nvim.
        runtime.escape_state = PassthroughEscapeState::PendingCtrlBackslash(
            tokio::time::Instant::now() - Duration::from_millis(1),
        );
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL))
            .await;
        assert_eq!(runtime.mode, AppMode::Passthrough(sid));
        assert!(runtime.escape_chord_deadline().is_none());

        // #26: Alt+Ctrl+\ in Passthrough must not arm the escape chord prefix.
        assert_eq!(
            key_event_to_pty_bytes(KeyEvent::new(
                KeyCode::Char('\\'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ))
            .as_deref(),
            Some([0x1b, 0x1c].as_slice())
        );
        runtime
            .handle_key(KeyEvent::new(
                KeyCode::Char('\\'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ))
            .await;
        assert!(runtime.escape_chord_deadline().is_none());
        assert_eq!(runtime.mode, AppMode::Passthrough(sid));

        // #23: rapid manual Passthrough exit -> re-entry bumps manual_passthrough_gen and
        // immediately returns RenderAction::PassthroughFull(sid).
        if let Some(h) = runtime.sessions.get_mut(sid) {
            h.lifecycle = SessionLifecycle::Running;
        }
        runtime.active_session_id = Some(sid);
        let gen0 = runtime
            .sessions
            .get(sid)
            .unwrap()
            .pty_control
            .manual_passthrough_gen();
        let a1 = runtime
            .handle_nvim_batch(vec![NvimIncoming::RequestPassthrough { session_id: sid }])
            .await;
        assert_eq!(a1, RenderAction::PassthroughFull(sid));
        let gen1 = runtime
            .sessions
            .get(sid)
            .unwrap()
            .pty_control
            .manual_passthrough_gen();
        assert!(gen1 > gen0);
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL))
            .await;
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL))
            .await;
        assert_eq!(runtime.mode, AppMode::Nvim);
        let a2 = runtime
            .handle_nvim_batch(vec![NvimIncoming::RequestPassthrough { session_id: sid }])
            .await;
        assert_eq!(a2, RenderAction::PassthroughFull(sid));
        let gen2 = runtime
            .sessions
            .get(sid)
            .unwrap()
            .pty_control
            .manual_passthrough_gen();
        assert!(gen2 > gen1);

        runtime.shutdown().await;
    }
}
