pub mod ansi;
pub mod headless;
pub mod history_ext;
pub mod jobs;
mod launcher;
pub mod lsp;
mod output_bridge;
pub mod plan;
pub mod posix;
pub mod pty;
mod pty_leader;
mod rc;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::builtins::Registration;
use brush_core::extensions::{DefaultErrorFormatter, ShellExtensionsImpl};
use brush_core::openfiles::{self, OpenFile};
use brush_core::{ProfileLoadBehavior, RcLoadBehavior, Shell, SourceInfo};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::session::HistoryStore;
use crate::shell::ansi::AnsiParser;
use crate::shell::history_ext::{HistoryExpandResult, NvshHistoryCommand, expand_history};
use crate::shell::jobs::{
    FgCommandTracker, JobOrigin, JobStatus, SharedJobState, NvshBgCommand, NvshDisownCommand,
    NvshExitCommand, NvshFgCommand, NvshJobTable, NvshJobsCommand, NvshKillCommand,
    NvshWaitCommand,
};
use crate::shell::launcher::{BgJobContext, CURRENT_BG_CTX, NvshProcessLauncher, NvshTaskSpawner};
use crate::shell::output_bridge::{OUTPUT_BATCH_MAX_LINES, OutputBridge};
pub use crate::shell::plan::{CommandPlan, is_command_complete};
use crate::shell::pty::{PassthroughGrid, PtyControl, PtySession};
use crate::shell::pty_leader::PtySessionLeader;
use crate::shell::rc::{build_startup_rc_files, load_rc_files};
use crate::types::{
    DEFAULT_OUTPUT_CREDITS, OutputCredits, OutputLine, PromptRender, RcFileSpec, SessionId,
    ShellEvent, ShellRequest, TermSize,
};

const INLINE_PIPE_WRITE_LIMIT: usize = 4096;

pub(crate) type NvshExtensions =
    ShellExtensionsImpl<DefaultErrorFormatter, NvshProcessLauncher, NvshTaskSpawner>;

/// Asynchronous shell execution engine backed by `brush-core`, `AnsiParser`, and `PtySession`.
pub struct ShellEngine {
    session_id: SessionId,
    shell: Shell<NvshExtensions>,
    pty: Option<PtySession>,
    leader: Arc<Mutex<Option<PtySessionLeader>>>,
    ansi: AnsiParser,
    bg_ansi: AnsiParser,
    event_tx: mpsc::UnboundedSender<ShellEvent>,
    passthrough_tx: watch::Sender<PassthroughGrid>,
    active_pgid: Arc<AtomicI32>,
    output_credits: Arc<OutputCredits>,
    passthrough_active: bool,
    jobs: Arc<SharedJobState>,
    history: HistoryStore,
    last_prompt: Option<PromptRender>,
}

impl Drop for ShellEngine {
    fn drop(&mut self) {
        // Drop the PTY master/slave and tear down PtySessionLeader explicitly so any
        // cloned subshell/ChildMonitor references cannot keep children alive past session drop.
        self.pty.take();
        if let Ok(mut guard) = self.leader.lock() {
            guard.take();
        }
    }
}

impl ShellEngine {
    /// Initialize a persistent `brush-core` shell and PTY session bound to `session_id`.
    pub async fn new(
        session_id: SessionId,
        initial_cwd: Option<PathBuf>,
        size: TermSize,
        event_tx: mpsc::UnboundedSender<ShellEvent>,
        rc_files: &[RcFileSpec],
    ) -> Result<Self> {
        Self::new_with_history(
            session_id,
            initial_cwd,
            size,
            event_tx,
            rc_files,
            HistoryStore::default(),
        )
        .await
    }

    /// Initialize a persistent shell session sharing a workspace `HistoryStore`.
    pub async fn new_with_history(
        session_id: SessionId,
        initial_cwd: Option<PathBuf>,
        size: TermSize,
        event_tx: mpsc::UnboundedSender<ShellEvent>,
        rc_files: &[RcFileSpec],
        history: HistoryStore,
    ) -> Result<Self> {
        Self::new_with_options(
            session_id,
            initial_cwd,
            size,
            event_tx,
            rc_files,
            history,
            posix::ShellInitOptions::default(),
        )
        .await
    }

    /// Initialize a persistent shell session with explicit POSIX/login/CLI init options.
    pub async fn new_with_options(
        session_id: SessionId,
        initial_cwd: Option<PathBuf>,
        size: TermSize,
        event_tx: mpsc::UnboundedSender<ShellEvent>,
        rc_files: &[RcFileSpec],
        history: HistoryStore,
        shell_options: posix::ShellInitOptions,
    ) -> Result<Self> {
        let pty = PtySession::new(size).context("create PTY session")?;
        let leader = Arc::new(Mutex::new(Some(
            PtySessionLeader::spawn(pty.slave_raw_fd()).context("spawn PTY session leader")?,
        )));
        let (passthrough_tx, _) = watch::channel(pty.grid_snapshot());
        let active_pgid = Arc::new(AtomicI32::new(0));
        let resume_alt_screen = Arc::new(AtomicBool::new(false));
        let jobs = Arc::new(SharedJobState {
            table: Mutex::new(NvshJobTable::default()),
            notify: Notify::new(),
            leader: Arc::clone(&leader),
            active_pgid: Arc::clone(&active_pgid),
            slave_path: pty.slave_path().cloned(),
            resume_alt_screen,
            next_child_id: AtomicU64::new(1),
            fg_tracker: Mutex::new(None),
            fg_suspended_job: AtomicU64::new(0),
            last_bg_pid: AtomicI32::new(0),
            warned_stopped_exit: AtomicBool::new(false),
        });
        // Every external command is spawned via the persistent PtySessionLeader so its
        // controlling terminal (`/dev/tty`) is nvsh's internal PTY (no SIGTTIN/SIGTTOU on
        // `fzf`/`vim`/`less`), while keeping the leader alive prevents macOS PTY vnode revocation.
        let eff_posix = shell_options.effective_posix();
        let builder = Shell::builder_with_extensions::<NvshExtensions>()
            .process_launcher(NvshProcessLauncher {
                active_pgid: Arc::clone(&active_pgid),
                leader: Some(Arc::clone(&leader)),
                jobs: Some(Arc::clone(&jobs)),
                history: Some(history.clone()),
            })
            .interactive(true)
            .login(shell_options.login)
            .posix(eff_posix)
            .sh_mode(shell_options.sh_mode)
            .maybe_shell_name(shell_options.shell_name.clone())
            .shell_args(shell_options.shell_args.clone())
            .external_cmd_leads_session(false)
            .rc(RcLoadBehavior::Skip)
            .profile(ProfileLoadBehavior::Skip);

        let builder = if shell_options.sh_mode {
            builder.builtins(posix::posix_sh_builtins())
        } else {
            builder
                .default_builtins(BuiltinSet::BashMode)
                .builtin("disown", Registration::of::<NvshDisownCommand>())
                .builtin("history", Registration::of::<NvshHistoryCommand>())
        };

        let mut shell = builder
            .builtin("jobs", Registration::of::<NvshJobsCommand>())
            .builtin("fg", Registration::of::<NvshFgCommand>())
            .builtin("bg", Registration::of::<NvshBgCommand>())
            .builtin("kill", Registration::of::<NvshKillCommand>())
            .builtin("wait", Registration::of::<NvshWaitCommand>())
            .builtin("exit", Registration::of::<NvshExitCommand>().special())
            .build()
            .await
            .context("build brush-core shell")?;

        posix::apply_runtime_options(&mut shell, &shell_options);

        if let Some(dir) = initial_cwd
            && dir.is_dir()
        {
            let _ = shell.set_working_dir(&dir);
        }

        // nvsh's PTY is an xterm-256color terminal emulator (vte + alacritty_terminal).
        // Always advertise xterm-256color so `clear`, `tput`, and TUI apps never fail on
        // host-specific terminfo (e.g. `dumb`, `xterm-kitty`, `alacritty`, `tmux-256color`).
        let mut term_var = brush_core::ShellVariable::new(brush_core::ShellValue::String(
            "xterm-256color".to_string(),
        ));
        term_var.export();
        let _ = shell.env_mut().set_global("TERM", term_var);

        // Clear brush-core's default `brush-\V$ ` PS1 so unconfigured sessions keep nvsh's `$ `
        // prefix; RC files or interactive `PS1=...` assignments opt into dynamic prompt rendering.
        let _ = shell.env_mut().unset("PS1");

        let startup_files = build_startup_rc_files(&shell, &shell_options, rc_files);
        if !startup_files.is_empty() {
            load_rc_files(
                &mut shell,
                session_id,
                &startup_files,
                &active_pgid,
                &event_tx,
            )
            .await;
        }

        Ok(Self {
            session_id,
            shell,
            pty: Some(pty),
            leader,
            ansi: AnsiParser::new(),
            bg_ansi: AnsiParser::new(),
            event_tx,
            passthrough_tx,
            active_pgid,
            output_credits: OutputCredits::new(DEFAULT_OUTPUT_CREDITS),
            passthrough_active: false,
            jobs,
            history,
            last_prompt: None,
        })
    }

    /// Return the session ID owning this shell engine.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Return the shared end-to-end output credit & interrupt coordinator for this session.
    pub fn output_credits(&self) -> Arc<OutputCredits> {
        Arc::clone(&self.output_credits)
    }

    /// Subscribe to live Passthrough terminal grid frames.
    pub fn subscribe_passthrough(&self) -> watch::Receiver<PassthroughGrid> {
        self.passthrough_tx.subscribe()
    }

    /// Create an independent `PtyControl` handle for non-blocking stdin/SIGINT/resize.
    pub fn pty_control(&self) -> io::Result<PtyControl> {
        self.pty
            .as_ref()
            .expect("pty present while idle")
            .control_handle(Arc::clone(&self.active_pgid))
    }

    /// Borrow the underlying PTY session.
    pub fn pty(&self) -> &PtySession {
        self.pty.as_ref().expect("pty present while idle")
    }

    /// Return the shell's current working directory as a UTF-8 string.
    pub fn cwd(&self) -> String {
        self.shell.working_dir().to_string_lossy().into_owned()
    }

    /// Run the actor loop until the request channel closes, `Shutdown` is received, or the shell exits.
    pub async fn run(&mut self, mut req_rx: mpsc::UnboundedReceiver<ShellRequest>) {
        let mut pending: VecDeque<ShellRequest> = VecDeque::new();
        self.refresh_prompt().await;

        loop {
            let req = if let Some(next) = pending.pop_front() {
                next
            } else {
                let (has_live_jobs, has_pty_bg) = {
                    let table = self.jobs.table_lock();
                    (table.has_live_jobs(), table.pty_bg_drain_target().is_some())
                };
                if has_live_jobs || has_pty_bg {
                    let jobs_ref = Arc::clone(&self.jobs);
                    enum IdleWake {
                        Request(ShellRequest),
                        Closed,
                        Drain,
                    }
                    let wake = {
                        let notified = jobs_ref.notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        tokio::select! {
                            maybe_req = req_rx.recv() => match maybe_req {
                                Some(req) => IdleWake::Request(req),
                                None => IdleWake::Closed,
                            },
                            _ = &mut notified => IdleWake::Drain,
                            _ = tokio::time::sleep(Duration::from_millis(15)) => IdleWake::Drain,
                        }
                    };
                    match wake {
                        IdleWake::Request(req) => req,
                        IdleWake::Closed => break,
                        IdleWake::Drain => {
                            self.drain_idle_pty_bg();
                            continue;
                        }
                    }
                } else {
                    match req_rx.recv().await {
                        Some(req) => req,
                        None => break,
                    }
                }
            };

            match req {
                ShellRequest::Execute {
                    cmd_id,
                    command,
                    stdin_input,
                } => {
                    self.drain_idle_pty_bg();
                    let should_exit = self
                        .execute_command(cmd_id, command, stdin_input, &mut req_rx, &mut pending)
                        .await;
                    if should_exit {
                        break;
                    }
                    self.refresh_prompt().await;
                }
                ShellRequest::Lsp { req_id, request } => {
                    let response = lsp::handle_lsp_request(&mut self.shell, request).await;
                    let _ = self.event_tx.send(ShellEvent::LspResponse {
                        session_id: self.session_id,
                        req_id,
                        response,
                    });
                }
                ShellRequest::Shutdown => break,
                other => self.handle_non_exec_request(other),
            }
        }
    }

    /// Drain PTY output produced by a `bg`-resumed PTY job while `ShellEngine` is Idle,
    /// routing completed lines to that job's original `cmd_id`.
    fn drain_idle_pty_bg(&mut self) {
        let Some((job_id, target_cmd_id, still_running)) =
            self.jobs.table_lock().pty_bg_drain_target()
        else {
            return;
        };
        let Some(pty) = self.pty.as_mut() else {
            return;
        };

        let mut buf = [0u8; 4096];
        let mut completed = Vec::new();
        loop {
            match pty.try_read_master(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let parsed = self.bg_ansi.feed(&buf[..n]);
                    completed.extend(parsed.completed_lines);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        if !still_running {
            if let Some(partial) = self.bg_ansi.flush_partial() {
                completed.push(partial);
            }
            self.jobs.table_lock().finish_pty_bg_drain(job_id);
        }

        for chunk in completed.chunks(OUTPUT_BATCH_MAX_LINES) {
            let credit = self.output_credits.try_acquire(target_cmd_id);
            let _ = self.event_tx.send(ShellEvent::OutputLines {
                rewind_lines: 0,
                session_id: self.session_id,
                cmd_id: target_cmd_id,
                lines: chunk.to_vec(),
                credit,
            });
        }
    }

    fn handle_non_exec_request(&mut self, req: ShellRequest) {
        match req {
            ShellRequest::CheckComplete { command, reply } => {
                let complete = is_command_complete(&command, &self.shell.parser_options());
                let _ = reply.send(complete);
            }
            ShellRequest::SetCwd { cwd } => {
                let prev = self.cwd();
                if self.shell.set_working_dir(&cwd).is_ok() {
                    let new_cwd = self.cwd();
                    if new_cwd != prev {
                        let _ = self.event_tx.send(ShellEvent::CwdChanged {
                            session_id: self.session_id,
                            cwd: new_cwd,
                        });
                    }
                }
            }
            ShellRequest::PtyInput(bytes) => {
                if let Some(pty) = self.pty.as_mut() {
                    let _ = pty.write_input(&bytes);
                }
            }
            ShellRequest::SendSigint => {
                if let Some(pty) = self.pty.as_mut() {
                    pty.send_sigint(self.active_pgid.load(Ordering::Relaxed));
                }
            }
            ShellRequest::Resize(size) => {
                if let Some(pty) = self.pty.as_mut() {
                    let _ = pty.resize(size);
                }
            }
            ShellRequest::SnapshotScreen(reply) => {
                let lines = self
                    .pty
                    .as_ref()
                    .map(|p| p.snapshot_lines())
                    .unwrap_or_default();
                let _ = reply.send(lines);
            }
            ShellRequest::Execute { .. }
            | ShellRequest::Lsp { .. }
            | ShellRequest::Shutdown => {
                unreachable!("Execute, Lsp, and Shutdown are handled in outer loop")
            }
        }
    }

    /// Execute a command; returns `true` when the engine loop should exit (`exit` builtin or `Shutdown`).
    async fn execute_command(
        &mut self,
        cmd_id: u64,
        mut command: String,
        stdin_input: Option<String>,
        req_rx: &mut mpsc::UnboundedReceiver<ShellRequest>,
        pending: &mut VecDeque<ShellRequest>,
    ) -> bool {
        let started = Instant::now();
        let prev_cwd = self.cwd();

        let trimmed_cmd = command.trim();
        if !trimmed_cmd.starts_with("exit") {
            self.jobs.warned_stopped_exit.store(false, Ordering::Release);
        }

        if stdin_input.is_none() && self.shell.options().enable_bang_style_history_substitution {
            let entries = self.history.entries();
            let (slice, pushed_raw) = if entries.last().map(String::as_str) == Some(command.as_str()) {
                (&entries[..entries.len() - 1], true)
            } else {
                (entries.as_slice(), false)
            };
            match expand_history(&command, slice) {
                HistoryExpandResult::Unchanged => {}
                HistoryExpandResult::Expanded(expanded) => {
                    if let Some(guard) = self.output_credits.acquire_for(cmd_id, || false) {
                        let _ = self.event_tx.send(ShellEvent::OutputLines {
                            rewind_lines: 0,
                            session_id: self.session_id,
                            cmd_id,
                            lines: vec![OutputLine {
                                text: expanded.clone(),
                                spans: vec![],
                            }],
                            credit: Some(guard),
                        });
                    }
                    if pushed_raw {
                        self.history.replace_last(expanded.clone());
                    } else {
                        self.history.push(self.session_id, expanded.clone());
                    }
                    command = expanded;
                }
                HistoryExpandResult::Error(msg) => {
                    if let Some(guard) = self.output_credits.acquire_for(cmd_id, || false) {
                        let _ = self.event_tx.send(ShellEvent::OutputLines {
                            rewind_lines: 0,
                            session_id: self.session_id,
                            cmd_id,
                            lines: vec![OutputLine {
                                text: msg,
                                spans: vec![],
                            }],
                            credit: Some(guard),
                        });
                    }
                    let _ = self.event_tx.send(ShellEvent::Finished {
                        session_id: self.session_id,
                        cmd_id,
                        exit_code: 1,
                        duration_ms: started.elapsed().as_millis() as u64,
                        cwd: prev_cwd,
                        exited_shell: false,
                    });
                    return false;
                }
            }
        }

        match plan::plan_command(&self.shell, &command, stdin_input.is_some()) {
            CommandPlan::JobShortcut { spec, background } => {
                command = plan::format_job_shortcut(&spec, background);
            }
            CommandPlan::Background {
                commands,
                trailing_fg,
            } => {
                let mut last_exited = false;
                let has_trailing = trailing_fg.is_some();
                let count = commands.len();
                for (idx, bg_cmd) in commands.into_iter().enumerate() {
                    let expanded = self.expand_bg_pid(&bg_cmd);
                    let emit_finished = !has_trailing && idx + 1 == count;
                    last_exited = self
                        .execute_background_command(cmd_id, expanded, started, prev_cwd.clone(), emit_finished)
                        .await;
                    if last_exited {
                        return true;
                    }
                }
                if let Some(fg_cmd) = trailing_fg {
                    command = self.expand_bg_pid(&fg_cmd);
                } else {
                    return last_exited;
                }
            }
            CommandPlan::Foreground { .. } => {
                command = self.expand_bg_pid(&command);
            }
        }

        self.ansi = AnsiParser::new();
        self.passthrough_active = false;

        let Ok((stdin_file, stdout_file, stderr_file)) = self
            .pty
            .as_ref()
            .expect("pty present")
            .clone_slave_stdio()
        else {
            let _ = self.event_tx.send(ShellEvent::Finished {
                session_id: self.session_id,
                cmd_id,
                exit_code: 1,
                duration_ms: started.elapsed().as_millis() as u64,
                cwd: self.cwd(),
                exited_shell: false,
            });
            return false;
        };

        let mut exec_params = self.shell.default_exec_params();
        if let Some(data) = stdin_input {
            let Ok((pipe_reader, mut pipe_writer)) = std::io::pipe() else {
                let _ = self.event_tx.send(ShellEvent::Finished {
                    session_id: self.session_id,
                    cmd_id,
                    exit_code: 1,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cwd: self.cwd(),
                    exited_shell: false,
                });
                return false;
            };

            if data.len() <= INLINE_PIPE_WRITE_LIMIT {
                let _ = pipe_writer.write_all(data.as_bytes());
                drop(pipe_writer);
            } else {
                tokio::task::spawn_blocking(move || {
                    let _ = pipe_writer.write_all(data.as_bytes());
                    drop(pipe_writer);
                });
            }

            exec_params.set_fd(0, OpenFile::PipeReader(Arc::new(pipe_reader)));
        } else {
            exec_params.set_fd(0, stdin_file);
        }
        exec_params.set_fd(1, stdout_file);
        exec_params.set_fd(2, stderr_file);

        let parser_options = self.shell.parser_options();
        let session_id = self.session_id;
        let pty_control = self.pty_control().ok();

        // Drain PTY output on a dedicated OS thread during `shell.run_string` so synchronous
        // blocking builtins (such as `read`) never stall output streaming or alt-screen detection.
        let mut pty = self.pty.take().expect("pty present");
        pty.set_manual_passthrough(false);
        pty.set_tui_passthrough(false);
        if !command.trim_start().starts_with("fg") {
            pty.reset_primary_screen();
        }
        let ansi = std::mem::take(&mut self.ansi);
        let passthrough_active = self.passthrough_active;
        let event_tx = self.event_tx.clone();
        let passthrough_tx = self.passthrough_tx.clone();
        let output_credits = Arc::clone(&self.output_credits);
        let reader_credits = Arc::clone(&output_credits);
        let done_flag = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::clone(&done_flag);
        let resume_alt = Arc::clone(&self.jobs.resume_alt_screen);
        resume_alt.store(false, Ordering::Release);

        let reader_handle = std::thread::Builder::new()
            .name(format!("nvsh-pty-read-{session_id}"))
            .spawn(move || {
                let mut pty = pty;
                let mut ansi = ansi;
                let mut passthrough_active = passthrough_active;
                let mut read_buf = [0u8; 4096];
                let mut bridge = OutputBridge {
                    session_id,
                    cmd_id,
                    pty: &mut pty,
                    ansi: &mut ansi,
                    event_tx: &event_tx,
                    passthrough_tx: &passthrough_tx,
                    passthrough_active: &mut passthrough_active,
                    last_manual_gen: 0,
                    credits: &reader_credits,
                    done: &reader_done,
                    pending_lines: VecDeque::new(),
                    pending_rewind: 0,
                    batch_started: None,
                    event_rx_closed: false,
                };

                while !reader_done.load(Ordering::Acquire) {
                    if reader_credits.is_closed() || bridge.event_rx_closed {
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd: bridge.pty.master_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 15) };
                    if rc > 0 {
                        bridge.drain_pty(&mut read_buf, false);
                    } else {
                        let _ = bridge.flush_batches(false, false);
                    }
                    if resume_alt.swap(false, Ordering::AcqRel) && !bridge.pty.is_alt_screen() {
                        bridge.pty.feed_terminal(b"\x1b[?1049h");
                    }
                    bridge.sync_passthrough(None, false, false);
                }
                bridge.drain_pty(&mut read_buf, true);
                (pty, ansi, passthrough_active)
            })
            .expect("spawn PTY reader thread");

        self.active_pgid.store(0, Ordering::Relaxed);
        let (stopped_tx, mut stopped_rx) = oneshot::channel::<i32>();
        let fg_tracker = FgCommandTracker::new(stopped_tx);
        self.jobs.fg_suspended_job.store(0, Ordering::Release);
        {
            *self
                .jobs
                .fg_tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&fg_tracker));
        }

        let mut shutdown_requested = false;
        let mut suspended_sig: Option<i32> = None;
        let mut req_closed = false;

        let exec_result = {
            let source_info = SourceInfo::from("nvsh");
            let run_fut = self
                .shell
                .run_string(command.clone(), &source_info, &exec_params);
            tokio::pin!(run_fut);

            loop {
                tokio::select! {
                    biased;
                    res = &mut run_fut => break Some(res),
                    Ok(sig) = &mut stopped_rx => {
                        fg_tracker
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .disarm_all();
                        suspended_sig = Some(sig);
                        break None;
                    }
                    maybe_req = req_rx.recv(), if !req_closed => {
                        match maybe_req {
                            Some(ShellRequest::Execute {
                                cmd_id: next_id,
                                command: next_cmd,
                                stdin_input: next_stdin,
                            }) => {
                                pending.push_back(ShellRequest::Execute {
                                    cmd_id: next_id,
                                    command: next_cmd,
                                    stdin_input: next_stdin,
                                });
                            }
                            Some(ShellRequest::CheckComplete { command, reply }) => {
                                let complete = is_command_complete(&command, &parser_options);
                                let _ = reply.send(complete);
                            }
                            Some(ShellRequest::Lsp { req_id, request }) => {
                                let _ = self.event_tx.send(ShellEvent::LspResponse {
                                    session_id,
                                    req_id,
                                    response: lsp::empty_response(&request),
                                });
                            }
                            Some(ShellRequest::SetCwd { cwd }) => {
                                pending.push_back(ShellRequest::SetCwd { cwd });
                            }
                            Some(ShellRequest::PtyInput(bytes)) => {
                                if let Some(ref ctrl) = pty_control {
                                    let _ = ctrl.write_input(&bytes);
                                }
                            }
                            Some(ShellRequest::SendSigint) => {
                                if let Some(ref ctrl) = pty_control {
                                    ctrl.send_sigint();
                                }
                            }
                            Some(ShellRequest::Resize(size)) => {
                                if let Some(ref ctrl) = pty_control {
                                    let _ = ctrl.resize_pty(size);
                                }
                                pending.push_back(ShellRequest::Resize(size));
                            }
                            Some(ShellRequest::SnapshotScreen(reply)) => {
                                let _ = reply.send(self.passthrough_tx.borrow().to_lines());
                            }
                            Some(ShellRequest::Shutdown) => {
                                output_credits.close();
                                if let Some(ref ctrl) = pty_control {
                                    ctrl.send_sigint();
                                }
                                shutdown_requested = true;
                                break None;
                            }
                            None => {
                                req_closed = true;
                            }
                        }
                    }
                }
            }
        };

        {
            *self
                .jobs
                .fg_tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
        drop(exec_params);
        done_flag.store(true, Ordering::Release);
        output_credits.wake_all();
        if let Ok((pty, ansi, passthrough_active)) = reader_handle.join() {
            self.pty = Some(pty);
            self.ansi = ansi;
            self.passthrough_active = passthrough_active;
        }

        let Self {
            shell,
            pty,
            ansi,
            event_tx,
            active_pgid,
            output_credits,
            passthrough_active,
            jobs,
            ..
        } = self;
        let pty = pty.as_mut().expect("pty restored");
        pty.set_manual_passthrough(false);
        pty.set_tui_passthrough(false);

        if shutdown_requested {
            if *passthrough_active || pty.is_raw_mode() {
                *passthrough_active = false;
                pty.restore_sane_mode();
            }
            if pty.is_alt_screen() {
                pty.feed_terminal(b"\x1b[?1049l");
            }
            active_pgid.store(0, Ordering::Relaxed);
            return true;
        }

        if let Some(sig) = suspended_sig {
            let saved_termios = pty.save_termios();
            let was_alt_screen = pty.is_alt_screen();
            if was_alt_screen {
                pty.feed_terminal(b"\x1b[?1049l");
            }
            if *passthrough_active {
                *passthrough_active = false;
                pty.restore_sane_mode();
                let _ = event_tx.send(ShellEvent::LeavePassthrough { session_id });
            } else if pty.is_raw_mode() {
                pty.restore_sane_mode();
            }
            active_pgid.store(0, Ordering::Relaxed);

            if let Some(partial) = ansi.flush_partial()
                && partial.text.trim() != "^Z"
                && !output_credits.is_interrupted(cmd_id)
                && !output_credits.is_closed()
                && let Some(guard) = output_credits.acquire_for(cmd_id, || false)
            {
                let _ = event_tx.send(ShellEvent::OutputLines {
                    session_id,
                    cmd_id,
                    lines: vec![partial],
                    rewind_lines: 0,
                    credit: Some(guard),
                });
            }

            let stopped_line = {
                let mut table = jobs.table_lock();
                let mut tracker = fg_tracker.lock().unwrap_or_else(PoisonError::into_inner);
                tracker.disarm_all();
                tracker.parked = true;
                let procs = std::mem::take(&mut tracker.procs);
                let pgid = procs.iter().map(|p| p.pgid).find(|&g| g > 0).unwrap_or(0);
                let lead_pid = procs.iter().map(|p| p.pid).find(|&p| p > 0).unwrap_or(pgid);
                let job_id = table.add_job(
                    pgid,
                    lead_pid,
                    command.clone(),
                    cmd_id,
                    JobOrigin::Pty,
                    JobStatus::Stopped(sig),
                    procs,
                    saved_termios,
                    was_alt_screen,
                );
                table
                    .get(job_id)
                    .map(|j| table.format_job_line(j, false))
                    .unwrap_or_default()
            };

            if !stopped_line.is_empty()
                && !output_credits.is_closed()
                && let Some(guard) = output_credits.acquire_for(cmd_id, || false)
            {
                let _ = event_tx.send(ShellEvent::OutputLines {
                    rewind_lines: 0,
                    session_id,
                    cmd_id,
                    lines: vec![OutputLine {
                        text: stopped_line,
                        spans: vec![],
                    }],
                    credit: Some(guard),
                });
            }

            let _ = event_tx.send(ShellEvent::Backgrounded { session_id, cmd_id });
            let cwd = shell.working_dir().to_string_lossy().into_owned();
            if cwd != prev_cwd {
                let _ = event_tx.send(ShellEvent::CwdChanged {
                    session_id,
                    cwd: cwd.clone(),
                });
            }
            let _ = event_tx.send(ShellEvent::Finished {
                session_id,
                cmd_id,
                exit_code: 128 + sig,
                duration_ms: started.elapsed().as_millis() as u64,
                cwd,
                exited_shell: false,
            });
            return false;
        }

        let fg_suspended_id = jobs.fg_suspended_job.swap(0, Ordering::AcqRel) as usize;
        if fg_suspended_id != 0 {
            let saved_termios = pty.save_termios();
            let was_alt_screen = pty.is_alt_screen();
            let mut table = jobs.table_lock();
            if let Some(job) = table.get_mut(fg_suspended_id)
                && job.origin == JobOrigin::Pty
            {
                job.saved_termios = saved_termios;
                job.was_alt_screen = was_alt_screen;
            }
        }

        if !output_credits.is_interrupted(cmd_id)
            && !output_credits.is_closed()
            && let Some(partial) = ansi.flush_partial()
            && !*passthrough_active
            && let Some(guard) = output_credits.acquire_for(cmd_id, || false)
        {
            let _ = event_tx.send(ShellEvent::OutputLines {
                session_id,
                cmd_id,
                lines: vec![partial],
                rewind_lines: 0,
                    credit: Some(guard),
            });
        }

        if *passthrough_active {
            *passthrough_active = false;
            pty.restore_sane_mode();
            let _ = event_tx.send(ShellEvent::LeavePassthrough { session_id });
        } else if pty.is_raw_mode() {
            pty.restore_sane_mode();
        }
        if pty.is_alt_screen() {
            pty.feed_terminal(b"\x1b[?1049l");
        }

        active_pgid.store(0, Ordering::Relaxed);

        let first_tok = command.split_whitespace().next().unwrap_or("");
        if !matches!(first_tok, "jobs" | "kill") {
            let done_lines = jobs.table_lock().take_done_notifications();
            if !done_lines.is_empty()
                && !output_credits.is_interrupted(cmd_id)
                && !output_credits.is_closed()
                && let Some(guard) = output_credits.acquire_for(cmd_id, || false)
            {
                let lines = done_lines
                    .into_iter()
                    .map(|text| OutputLine {
                        text,
                        spans: vec![],
                    })
                    .collect();
                let _ = event_tx.send(ShellEvent::OutputLines {
                    session_id,
                    cmd_id,
                    lines,
                    rewind_lines: 0,
                    credit: Some(guard),
                });
            }
        }

        let exec_result = exec_result.expect("exec_result present unless shutdown_requested");
        let exited_shell = matches!(&exec_result, Ok(res) if res.is_exit());
        let exit_code = match &exec_result {
            Ok(res) => i32::from(u8::from(res.exit_code)),
            Err(_) => 1,
        };
        let cwd = shell.working_dir().to_string_lossy().into_owned();
        if cwd != prev_cwd {
            let _ = event_tx.send(ShellEvent::CwdChanged {
                session_id,
                cwd: cwd.clone(),
            });
        }
        let _ = event_tx.send(ShellEvent::Finished {
            session_id,
            cmd_id,
            exit_code,
            duration_ms: started.elapsed().as_millis() as u64,
            cwd,
            exited_shell,
        });

        exited_shell
    }

    /// Execute `PROMPT_COMMAND` (preserving `$?`) and compose dynamic `PS1` if set.
    async fn refresh_prompt(&mut self) {
        let saved_status = self.shell.save_command_status();
        let prev_cwd = self.cwd();

        let prompt_cmds: Vec<String> = match self
            .shell
            .env()
            .get("PROMPT_COMMAND")
            .map(|(_, v)| v.value().clone())
        {
            Some(brush_core::ShellValue::String(s)) if !s.trim().is_empty() => vec![s],
            Some(brush_core::ShellValue::IndexedArray(map)) => map
                .values()
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .collect(),
            _ => Vec::new(),
        };

        if !prompt_cmds.is_empty() {
            let mut exec_params = self.shell.default_exec_params();
            if let Ok(null_in) = openfiles::null() {
                exec_params.set_fd(0, null_in);
            }
            if let Ok(null_out) = openfiles::null() {
                exec_params.set_fd(1, null_out);
            }
            if let Ok(null_err) = openfiles::null() {
                exec_params.set_fd(2, null_err);
            }
            let prev_interactive = self.shell.options().interactive;
            self.shell.options_mut().interactive = false;
            let source_info = SourceInfo::from("PROMPT_COMMAND");
            for cmd in prompt_cmds {
                let _ = self.shell.run_string(cmd, &source_info, &exec_params).await;
            }
            self.shell.options_mut().interactive = prev_interactive;
        }

        let next_cwd = self.cwd();
        if next_cwd != prev_cwd {
            let _ = self.event_tx.send(ShellEvent::CwdChanged {
                session_id: self.session_id,
                cwd: next_cwd,
            });
        }

        let has_ps1 = self
            .shell
            .env()
            .get_str("PS1", &self.shell)
            .is_some_and(|s| !s.is_empty());

        let (pre_lines, prefix) = if has_ps1 {
            match self.shell.compose_prompt().await {
                Ok(expanded) if !expanded.is_empty() => {
                    let mut parser = AnsiParser::new();
                    let pre = parser.feed(expanded.as_bytes()).completed_lines;
                    let inline = parser.flush_partial().unwrap_or(OutputLine {
                        text: String::new(),
                        spans: Vec::new(),
                    });
                    (pre, Some(inline))
                }
                _ => (Vec::new(), None),
            }
        } else {
            (Vec::new(), None)
        };

        let custom_ps2 = self
            .shell
            .env()
            .get_str("PS2", &self.shell)
            .is_some_and(|s| s.as_ref() != "> ");

        let continuation = if custom_ps2 {
            match self.shell.compose_continuation_prompt().await {
                Ok(expanded) => {
                    let mut parser = AnsiParser::new();
                    let completed = parser.feed(expanded.as_bytes()).completed_lines;
                    let last = parser
                        .flush_partial()
                        .or_else(|| completed.into_iter().last())
                        .unwrap_or(OutputLine {
                            text: String::new(),
                            spans: Vec::new(),
                        });
                    Some(last)
                }
                Err(_) => None,
            }
        } else {
            None
        };

        let next_prompt = if prefix.is_some() || continuation.is_some() {
            Some(PromptRender {
                pre_lines,
                prefix,
                continuation,
            })
        } else {
            None
        };

        self.shell.restore_command_status(saved_status);

        if next_prompt != self.last_prompt {
            self.last_prompt = next_prompt.clone();
            let _ = self.event_tx.send(ShellEvent::PromptUpdated {
                session_id: self.session_id,
                prompt: next_prompt,
            });
        }
    }

    fn expand_bg_pid(&self, command: &str) -> String {
        let pid = self.jobs.last_bg_pid.load(Ordering::Acquire);
        plan::expand_last_bg_pid(command, (pid > 0).then_some(pid))
    }

    async fn execute_background_command(
        &mut self,
        cmd_id: u64,
        command: String,
        started: Instant,
        prev_cwd: String,
        emit_finished: bool,
    ) -> bool {
        let session_id = self.session_id;
        // Validate syntax while still interactive so parse errors never trigger non-interactive
        // shell termination (`ExitShell`).
        if let Err(err) = self.shell.parse_string(&command) {
            if !self.output_credits.is_closed()
                && !self.output_credits.is_interrupted(cmd_id)
                && let Some(guard) = self.output_credits.acquire_for(cmd_id, || false)
            {
                let _ = self.event_tx.send(ShellEvent::OutputLines {
                    session_id,
                    cmd_id,
                    lines: vec![OutputLine {
                        text: format!("nvsh: {err}"),
                        spans: vec![],
                    }],
                    rewind_lines: 0,
                    credit: Some(guard),
                });
            }
            if emit_finished {
                let _ = self.event_tx.send(ShellEvent::Finished {
                    session_id,
                    cmd_id,
                    exit_code: 2,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cwd: self.cwd(),
                    exited_shell: false,
                });
            }
            return false;
        }

        let Ok((mut pipe_reader, pipe_writer)) = std::io::pipe() else {
            if emit_finished {
                let _ = self.event_tx.send(ShellEvent::Finished {
                    session_id,
                    cmd_id,
                    exit_code: 1,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cwd: self.cwd(),
                    exited_shell: false,
                });
            }
            return false;
        };

        let mut exec_params = self.shell.default_exec_params();
        if let Ok(null_fd) = openfiles::null() {
            exec_params.set_fd(0, null_fd);
        }
        let writer = Arc::new(pipe_writer);
        exec_params.set_fd(1, OpenFile::PipeWriter(Arc::clone(&writer)));
        exec_params.set_fd(2, OpenFile::PipeWriter(Arc::clone(&writer)));

        let bg_event_tx = self.event_tx.clone();
        let bg_credits = Arc::clone(&self.output_credits);
        tokio::task::spawn_blocking(move || {
            let mut ansi = AnsiParser::new();
            let mut buf = [0u8; 4096];
            let mut stopped = false;
            while !stopped {
                if bg_credits.is_closed() || bg_credits.is_interrupted(cmd_id) {
                    break;
                }
                match pipe_reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let parsed = ansi.feed(&buf[..n]);
                        let mut iter = parsed.completed_lines.into_iter().peekable();
                        while iter.peek().is_some() {
                            let Some(guard) = bg_credits.acquire_for(cmd_id, || false) else {
                                stopped = true;
                                break;
                            };
                            let batch: Vec<OutputLine> =
                                iter.by_ref().take(OUTPUT_BATCH_MAX_LINES).collect();
                            if bg_event_tx
                                .send(ShellEvent::OutputLines {
                                    session_id,
                                    cmd_id,
                                    lines: batch,
                                    rewind_lines: 0,
                    credit: Some(guard),
                                })
                                .is_err()
                            {
                                stopped = true;
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if !stopped
                && !bg_credits.is_closed()
                && !bg_credits.is_interrupted(cmd_id)
                && let Some(partial) = ansi.flush_partial()
                && let Some(guard) = bg_credits.acquire_for(cmd_id, || false)
            {
                let _ = bg_event_tx.send(ShellEvent::OutputLines {
                    session_id,
                    cmd_id,
                    lines: vec![partial],
                    rewind_lines: 0,
                    credit: Some(guard),
                });
            }
        });

        let job_id = self.jobs.table_lock().add_job(
            0,
            0,
            command.clone(),
            cmd_id,
            JobOrigin::AsyncPipe,
            JobStatus::Running,
            Vec::new(),
            None,
            false,
        );
        let first_spawn = Arc::new(Notify::new());
        let bg_ctx = BgJobContext {
            job_id,
            active_tasks: Arc::new(AtomicUsize::new(0)),
            first_spawn: Arc::clone(&first_spawn),
            jobs: Arc::clone(&self.jobs),
        };

        // Drain any stale completed jobs from `brush-core` before launching so the
        // `first_spawn` wait loop below only reacts to this command completing without a child.
        let _ = self.shell.jobs_mut().poll();

        let prev_interactive = self.shell.options().interactive;
        self.shell.options_mut().interactive = false;
        let source_info = SourceInfo::from("nvsh");
        let exec_result = CURRENT_BG_CTX
            .scope(
                Some(bg_ctx.clone()),
                self.shell.run_string(command, &source_info, &exec_params),
            )
            .await;
        self.shell.options_mut().interactive = prev_interactive;

        // Wait briefly for the async tokio task to spawn its first external child so its real
        // PID is recorded in `NvshJobTable` and `[N] <pid>` is printed before returning Idle.
        let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        let mut lead_pid = 0;
        loop {
            let notified = first_spawn.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let table = self.jobs.table_lock();
                if let Some(job) = table.get(job_id)
                    && job.lead_pid > 0
                {
                    lead_pid = job.lead_pid;
                    break;
                }
            }
            if bg_ctx.active_tasks.load(Ordering::Acquire) == 0 {
                break;
            }
            if tokio::time::Instant::now() >= wait_deadline {
                break;
            }
            let finished_without_child = self
                .shell
                .jobs_mut()
                .poll()
                .map(|done| !done.is_empty())
                .unwrap_or(false);
            if finished_without_child {
                break;
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }

        if lead_pid > 0 {
            self.jobs.last_bg_pid.store(lead_pid, Ordering::Release);
            if !self.output_credits.is_closed()
                && !self.output_credits.is_interrupted(cmd_id)
                && let Some(guard) = self.output_credits.acquire_for(cmd_id, || false)
            {
                let _ = self.event_tx.send(ShellEvent::OutputLines {
                    rewind_lines: 0,
                    session_id,
                    cmd_id,
                    lines: vec![OutputLine {
                        text: format!("[{job_id}] {lead_pid}"),
                        spans: vec![],
                    }],
                    credit: Some(guard),
                });
            }
        } else if bg_ctx.active_tasks.load(Ordering::Acquire) == 0 {
            let mut table = self.jobs.table_lock();
            if table.get(job_id).is_some_and(|j| j.procs.is_empty()) {
                table.remove_job(job_id);
            }
        }

        // Drop our local copy of PipeWriter so EOF fires as soon as the background task finishes.
        drop(writer);
        drop(exec_params);

        let exited_shell = matches!(&exec_result, Ok(res) if res.is_exit());
        let exit_code = match &exec_result {
            Ok(res) => i32::from(u8::from(res.exit_code)),
            Err(_) => 1,
        };
        let cwd = self.cwd();

        if !emit_finished {
            return exited_shell;
        }
        let _ = self
            .event_tx
            .send(ShellEvent::Backgrounded { session_id, cmd_id });
        if cwd != prev_cwd {
            let _ = self.event_tx.send(ShellEvent::CwdChanged {
                session_id,
                cwd: cwd.clone(),
            });
        }
        let _ = self.event_tx.send(ShellEvent::Finished {
            session_id,
            cmd_id,
            exit_code,
            duration_ms: started.elapsed().as_millis() as u64,
            cwd,
            exited_shell,
        });

        exited_shell
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use crate::types::OutputLine;
    use tokio::sync::oneshot;

    const TEST_SESSION_ID: SessionId = 42;

    async fn spawn_test_engine(
        session_id: SessionId,
        initial_cwd: Option<PathBuf>,
    ) -> (
        mpsc::UnboundedSender<ShellRequest>,
        mpsc::UnboundedReceiver<ShellEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_test_engine_with_rc(session_id, initial_cwd, &[]).await
    }

    async fn spawn_test_engine_with_rc(
        session_id: SessionId,
        initial_cwd: Option<PathBuf>,
        rc_files: &[RcFileSpec],
    ) -> (
        mpsc::UnboundedSender<ShellRequest>,
        mpsc::UnboundedReceiver<ShellEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(
            session_id,
            initial_cwd,
            TermSize::default(),
            event_tx,
            rc_files,
        )
        .await
        .unwrap();
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });
        (req_tx, event_rx, handle)
    }

    async fn run_cmd(
        req_tx: &mpsc::UnboundedSender<ShellRequest>,
        event_rx: &mut mpsc::UnboundedReceiver<ShellEvent>,
        cmd_id: u64,
        command: &str,
        stdin_input: Option<String>,
    ) -> (Vec<OutputLine>, i32, String, bool) {
        req_tx
            .send(ShellRequest::Execute {
                cmd_id,
                command: command.to_string(),
                stdin_input,
            })
            .unwrap();

        let mut lines = Vec::new();
        while let Some(ev) = event_rx.recv().await {
            match ev {
                ShellEvent::OutputLines {
                    session_id,
                    cmd_id: id,
                    lines: chunk,
                    ..
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    assert_eq!(id, cmd_id);
                    lines.extend(chunk);
                }
                ShellEvent::Finished {
                    session_id,
                    cmd_id: id,
                    exit_code,
                    cwd,
                    exited_shell,
                    ..
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    assert_eq!(id, cmd_id);
                    return (lines, exit_code, cwd, exited_shell);
                }
                _ => {}
            }
        }
        panic!("shell event channel closed before Finished");
    }

    #[tokio::test]
    async fn shell_engine_executes_commands_persists_cwd_and_extracts_ansi() {
        let (req_tx, mut event_rx, handle) = spawn_test_engine(TEST_SESSION_ID, None).await;

        let (lines, code, _, exited) =
            run_cmd(&req_tx, &mut event_rx, 1, "echo hello", None).await;
        assert_eq!(code, 0);
        assert!(!exited);
        assert_eq!(
            lines,
            vec![OutputLine {
                text: "hello".to_string(),
                spans: vec![],
            }]
        );

        let (_, code, cwd, _) = run_cmd(&req_tx, &mut event_rx, 2, "cd /tmp", None).await;
        assert_eq!(code, 0);
        assert!(cwd.ends_with("/tmp"), "unexpected cwd: {cwd}");

        let (lines, code, _, _) = run_cmd(&req_tx, &mut event_rx, 3, "pwd", None).await;
        assert_eq!(code, 0);
        assert!(
            lines.iter().any(|l| l.text.ends_with("/tmp")),
            "expected /tmp in pwd output, got {lines:?}"
        );

        let (lines, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            4,
            "printf '\\033[31mred\\033[0m\\n'",
            None,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "red");
        assert_eq!(lines[0].spans.len(), 1);
        assert_eq!(lines[0].spans[0].fg, Some(crate::types::AnsiColor::Indexed(1)));

        let (_, code, _, _) = run_cmd(&req_tx, &mut event_rx, 5, "false", None).await;
        assert_ne!(code, 0);

        let (reply_tx, reply_rx) = oneshot::channel();
        req_tx
            .send(ShellRequest::CheckComplete {
                command: "if true; then".to_string(),
                reply: reply_tx,
            })
            .unwrap();
        assert!(!reply_rx.await.unwrap());

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn shell_engine_supports_pipe_filter_stdin_small_and_large() {
        let (req_tx, mut event_rx, handle) = spawn_test_engine(TEST_SESSION_ID, None).await;

        let (lines, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            1,
            "grep match_me",
            Some("skip\nfirst match_me\nother\nsecond match_me\n".to_string()),
        )
        .await;
        assert_eq!(code, 0);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["first match_me", "second match_me"]);

        // Large stdin (> 4KB) exercises the spawned blocking writer path without deadlocking.
        let large_input = "line\n".repeat(4000); // 20 KB
        let (lines, code, _, _) =
            run_cmd(&req_tx, &mut event_rx, 2, "wc -l", Some(large_input)).await;
        assert_eq!(code, 0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text.trim(), "4000");

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn shell_engine_handles_set_cwd_viewport_clear_and_exit() {
        let (req_tx, mut event_rx, handle) =
            spawn_test_engine(TEST_SESSION_ID, Some(PathBuf::from("/"))).await;

        // SetCwd updates shell cwd and emits CwdChanged.
        req_tx
            .send(ShellRequest::SetCwd {
                cwd: "/tmp".to_string(),
            })
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("expected CwdChanged")
            .unwrap();
        match ev {
            ShellEvent::CwdChanged { session_id, cwd } => {
                assert_eq!(session_id, TEST_SESSION_ID);
                assert!(cwd.ends_with("/tmp"), "unexpected cwd: {cwd}");
            }
            other => panic!("expected CwdChanged, got {other:?}"),
        }

        // ViewportClear emitted on CSI 2 J outside Passthrough mode.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 20,
                command: "printf '\\033[H\\033[2J'".to_string(),
                stdin_input: None,
            })
            .unwrap();
        let mut saw_clear = false;
        while let Some(ev) = event_rx.recv().await {
            match ev {
                ShellEvent::ViewportClear { session_id } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    saw_clear = true;
                }
                ShellEvent::Finished {
                    cmd_id: 20,
                    exit_code,
                    ..
                } => {
                    assert_eq!(exit_code, 0);
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_clear, "expected ViewportClear event");

        // `exit 0` emits Finished with exited_shell=true and terminates engine loop cleanly.
        let (_, code, _, exited) = run_cmd(&req_tx, &mut event_rx, 21, "exit 0", None).await;
        assert_eq!(code, 0);
        assert!(exited, "expected exited_shell=true for `exit 0`");

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("engine task should exit cleanly after `exit 0`")
            .unwrap();
    }

    #[tokio::test]
    async fn shell_engine_isolates_background_job_output_by_cmd_id() {
        let (req_tx, mut event_rx, handle) = spawn_test_engine(TEST_SESSION_ID, None).await;

        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 30,
                command: "sleep 0.08 && echo bg_isolated &".to_string(),
                stdin_input: None,
            })
            .unwrap();

        let mut saw_backgrounded = false;
        let mut saw_bg_finished = false;
        let mut bg_lines = Vec::new();
        while !saw_bg_finished {
            match tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
                .await
                .expect("background submission should return immediately")
                .unwrap()
            {
                ShellEvent::Backgrounded {
                    session_id,
                    cmd_id: 30,
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    saw_backgrounded = true;
                }
                ShellEvent::OutputLines {
                    session_id,
                    cmd_id: 30,
                    lines,
                    ..
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    bg_lines.extend(lines);
                }
                ShellEvent::Finished {
                    session_id,
                    cmd_id: 30,
                    exit_code,
                    exited_shell,
                    ..
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    assert_eq!(exit_code, 0);
                    assert!(!exited_shell);
                    saw_bg_finished = true;
                }
                _ => {}
            }
        }
        assert!(saw_backgrounded, "expected Backgrounded event");

        // Run a foreground command immediately while the background job is still sleeping.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 31,
                command: "echo fg_clean".to_string(),
                stdin_input: None,
            })
            .unwrap();

        let mut fg_lines = Vec::new();
        let mut fg_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !fg_done || !bg_lines.iter().any(|l| l.text == "bg_isolated") {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(remaining, event_rx.recv())
                .await
                .expect("timed out waiting for bg_isolated and fg_clean")
                .unwrap();
            match ev {
                ShellEvent::OutputLines {
                    cmd_id: 30, lines, ..
                } => bg_lines.extend(lines),
                ShellEvent::OutputLines {
                    cmd_id: 31, lines, ..
                } => fg_lines.extend(lines),
                ShellEvent::Finished {
                    cmd_id: 31,
                    exit_code,
                    ..
                } => {
                    assert_eq!(exit_code, 0);
                    fg_done = true;
                }
                _ => {}
            }
        }

        assert_eq!(
            fg_lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["fg_clean"]
        );
        assert!(
            bg_lines.iter().any(|l| l.text == "bg_isolated"),
            "expected bg_isolated tagged with cmd_id=30, got {bg_lines:?}"
        );

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn shell_engine_detects_alt_screen_passthrough_and_sigint() {
        let (req_tx, mut event_rx, handle) = spawn_test_engine(TEST_SESSION_ID, None).await;

        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 10,
                command: "printf '\\033[?1049h\\033[1;1Hhello-alt'; sleep 0.05; printf '\\033[?1049l'"
                    .to_string(),
                stdin_input: None,
            })
            .unwrap();

        let mut saw_enter = false;
        let mut saw_redraw = false;
        let mut saw_leave = false;
        let mut out_lines = Vec::new();
        loop {
            match event_rx.recv().await.unwrap() {
                ShellEvent::EnterPassthrough { session_id } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    saw_enter = true;
                }
                ShellEvent::PassthroughRedraw { session_id } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    saw_redraw = true;
                }
                ShellEvent::LeavePassthrough { session_id } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    saw_leave = true;
                }
                ShellEvent::OutputLines { lines, .. } => out_lines.extend(lines),
                ShellEvent::Finished {
                    cmd_id, exit_code, ..
                } => {
                    assert_eq!(cmd_id, 10);
                    assert_eq!(exit_code, 0, "out_lines={out_lines:?}");
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_enter, "expected EnterPassthrough");
        assert!(saw_redraw, "expected PassthroughRedraw");
        assert!(saw_leave, "expected LeavePassthrough");

        // Verify SendSigint interrupts a long-running foreground command quickly.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 11,
                command: "sleep 10".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        req_tx.send(ShellRequest::SendSigint).unwrap();

        let exit_code = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished {
                    cmd_id: 11,
                    exit_code,
                    ..
                } = ev
                {
                    return exit_code;
                }
            }
            panic!("channel closed");
        })
        .await
        .expect("sleep 10 should be interrupted by SIGINT");
        assert_ne!(exit_code, 0);

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    fn unique_rc_temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nvsh_rc_test_{name}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn shell_engine_rc_loads_env_aliases_and_functions_silently() {
        let dir = unique_rc_temp_dir("env_alias_fn");
        let rc_path = dir.join("init.sh");
        std::fs::write(
            &rc_path,
            "export NVSH_RC_VAR=from_rc\n\
             alias nvsh_rc_alias='echo alias_ok'\n\
             nvsh_rc_fn() { printf 'fn:%s\\n' \"$1\"; }\n",
        )
        .unwrap();

        let specs = vec![RcFileSpec {
            path: rc_path.to_string_lossy().into_owned(),
            optional: false,
        }];
        let (req_tx, mut event_rx, handle) =
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &specs).await;

        // Silent RC file emits no RcOutput event.
        assert!(
            event_rx.try_recv().is_err(),
            "silent RC file must not emit ShellEvent::RcOutput"
        );

        let (lines, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            1,
            "printf '%s\\n' \"$NVSH_RC_VAR\"",
            None,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["from_rc"]
        );

        let (lines, code, _, _) = run_cmd(&req_tx, &mut event_rx, 2, "nvsh_rc_alias", None).await;
        assert_eq!(code, 0);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["alias_ok"]
        );

        let (lines, code, _, _) = run_cmd(&req_tx, &mut event_rx, 3, "nvsh_rc_fn arg42", None).await;
        assert_eq!(code, 0);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["fn:arg42"]
        );

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shell_engine_rc_handles_missing_optional_and_explicit_files() {
        let dir = unique_rc_temp_dir("missing");
        let missing_opt = dir.join("missing_optional.sh").to_string_lossy().into_owned();
        let missing_exp = dir.join("missing_explicit.sh").to_string_lossy().into_owned();

        // Missing optional file is silently skipped with no events.
        let (req_tx, mut event_rx, handle) = spawn_test_engine_with_rc(
            TEST_SESSION_ID,
            None,
            &[RcFileSpec {
                path: missing_opt.clone(),
                optional: true,
            }],
        )
        .await;
        assert!(event_rx.try_recv().is_err());
        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();

        // Missing explicit file emits warning RcOutput without failing ShellEngine::new.
        let (req_tx, mut event_rx, handle) = spawn_test_engine_with_rc(
            TEST_SESSION_ID,
            None,
            &[
                RcFileSpec {
                    path: missing_opt,
                    optional: true,
                },
                RcFileSpec {
                    path: missing_exp.clone(),
                    optional: false,
                },
            ],
        )
        .await;

        let ev = event_rx.try_recv().expect("expected RcOutput warning");
        match ev {
            ShellEvent::RcOutput {
                session_id,
                label,
                lines,
            } => {
                assert_eq!(session_id, TEST_SESSION_ID);
                assert_eq!(label, format!("source {missing_exp}"));
                assert_eq!(
                    lines,
                    vec![OutputLine {
                        text: format!("nvsh: {missing_exp}: No such file or directory"),
                        spans: vec![],
                    }]
                );
            }
            other => panic!("expected RcOutput, got {other:?}"),
        }
        assert!(event_rx.try_recv().is_err());

        // Shell remains usable after missing explicit RC warning.
        let (lines, code, _, _) = run_cmd(&req_tx, &mut event_rx, 1, "echo alive", None).await;
        assert_eq!(code, 0);
        assert_eq!(lines[0].text, "alive");

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shell_engine_rc_captures_stdout_stderr_ansi_partial_and_cwd_change() {
        let dir = unique_rc_temp_dir("capture_ansi");
        let sub_dir = dir.join("target_sub");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let rc1 = dir.join("rc1.sh");
        let rc2 = dir.join("rc2.sh");
        std::fs::write(
            &rc1,
            format!(
                "printf '\\033[32mgreen_rc\\033[0m\\n'\n\
                 echo err_rc >&2\n\
                 cd '{}'\n",
                sub_dir.display()
            ),
        )
        .unwrap();
        std::fs::write(&rc2, "printf 'partial_tail'").unwrap();

        let p1 = rc1.to_string_lossy().into_owned();
        let p2 = rc2.to_string_lossy().into_owned();
        let specs = vec![
            RcFileSpec {
                path: p1.clone(),
                optional: false,
            },
            RcFileSpec {
                path: p2.clone(),
                optional: false,
            },
        ];

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(
            TEST_SESSION_ID,
            Some(dir.clone()),
            TermSize::default(),
            event_tx,
            &specs,
        )
        .await
        .unwrap();
        assert!(
            engine.cwd().ends_with("target_sub"),
            "expected cwd changed to target_sub, got {}",
            engine.cwd()
        );
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });

        let mut saw_cwd_changed = false;
        let mut rc_output = None;
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                ShellEvent::CwdChanged { session_id, cwd } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    assert!(cwd.ends_with("target_sub"), "unexpected cwd: {cwd}");
                    saw_cwd_changed = true;
                }
                ShellEvent::RcOutput {
                    session_id,
                    label,
                    lines,
                } => {
                    assert_eq!(session_id, TEST_SESSION_ID);
                    assert!(rc_output.is_none(), "expected single RcOutput event");
                    rc_output = Some((label, lines));
                }
                other => panic!("unexpected startup event: {other:?}"),
            }
        }
        assert!(saw_cwd_changed, "expected CwdChanged when RC runs cd");

        let (label, lines) = rc_output.expect("expected RcOutput");
        assert_eq!(label, format!("source {p1}, {p2}"));
        let green = lines
            .iter()
            .find(|l| l.text == "green_rc")
            .expect("expected green_rc line");
        assert_eq!(green.spans.len(), 1);
        assert_eq!(green.spans[0].fg, Some(crate::types::AnsiColor::Indexed(2)));
        assert!(
            lines.iter().any(|l| l.text == "err_rc"),
            "expected stderr line in {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.text == "partial_tail"),
            "expected flushed partial line in {lines:?}"
        );

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shell_engine_rc_continues_after_source_syntax_and_runtime_errors() {
        let dir = unique_rc_temp_dir("errors");
        let dir_as_rc = dir.join("not_a_file");
        std::fs::create_dir_all(&dir_as_rc).unwrap();
        let syntax_rc = dir.join("syntax_err.sh");
        let runtime_rc = dir.join("runtime_err.sh");
        let final_rc = dir.join("final_ok.sh");

        std::fs::write(&syntax_rc, "if then fi\n").unwrap();
        std::fs::write(&runtime_rc, "nvsh_nonexistent_rc_cmd_987654\n").unwrap();
        std::fs::write(&final_rc, "export NVSH_SURVIVED_RC_ERRORS=yes\n").unwrap();

        let specs = vec![
            RcFileSpec {
                path: dir_as_rc.to_string_lossy().into_owned(),
                optional: false,
            },
            RcFileSpec {
                path: syntax_rc.to_string_lossy().into_owned(),
                optional: false,
            },
            RcFileSpec {
                path: runtime_rc.to_string_lossy().into_owned(),
                optional: false,
            },
            RcFileSpec {
                path: final_rc.to_string_lossy().into_owned(),
                optional: false,
            },
        ];

        let (req_tx, mut event_rx, handle) =
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &specs).await;

        let ev = event_rx.try_recv().expect("expected RcOutput with errors");
        match ev {
            ShellEvent::RcOutput {
                session_id, lines, ..
            } => {
                assert_eq!(session_id, TEST_SESSION_ID);
                assert!(
                    lines.iter().any(|l| l.text.starts_with("nvsh: ")),
                    "expected nvsh error line from directory source failure, got {lines:?}"
                );
                assert!(
                    lines.len() >= 2,
                    "expected captured error diagnostics from broken RC files, got {lines:?}"
                );
            }
            other => panic!("expected RcOutput, got {other:?}"),
        }

        let (lines, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            1,
            "printf '%s\\n' \"$NVSH_SURVIVED_RC_ERRORS\"",
            None,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["yes"]
        );

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn shell_engine_rc_expands_tilde_and_shell_env_vars_safely() {
        let dir = unique_rc_temp_dir("expand_shell_env");
        let fake_home = dir.join("fake_home");
        let nested = fake_home.join("nested_cfg");
        std::fs::create_dir_all(&nested).unwrap();

        let bootstrap_rc = dir.join("bootstrap.sh");
        std::fs::write(
            &bootstrap_rc,
            format!(
                "HOME='{}'\n\
                 export NVSH_RC_SUBDIR=nested_cfg\n",
                fake_home.display()
            ),
        )
        .unwrap();
        std::fs::write(
            fake_home.join("tilde_rc.sh"),
            "export NVSH_FROM_TILDE=tilde_loaded\n",
        )
        .unwrap();
        std::fs::write(
            nested.join("var_rc.sh"),
            "export NVSH_FROM_VARS=vars_loaded\n",
        )
        .unwrap();

        let specs = vec![
            RcFileSpec {
                path: bootstrap_rc.to_string_lossy().into_owned(),
                optional: false,
            },
            RcFileSpec {
                path: "~/tilde_rc.sh".to_string(),
                optional: false,
            },
            RcFileSpec {
                path: "$HOME/${NVSH_RC_SUBDIR}/var_rc.sh".to_string(),
                optional: false,
            },
        ];

        let (req_tx, mut event_rx, handle) =
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &specs).await;
        assert!(
            event_rx.try_recv().is_err(),
            "all expanded RC files exist and are silent"
        );

        let (lines, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            1,
            "printf '%s|%s\\n' \"$NVSH_FROM_TILDE\" \"$NVSH_FROM_VARS\"",
            None,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            vec!["tilde_loaded|vars_loaded"]
        );

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bg_with_trailing_fg_does_not_emit_backgrounded_and_bad_syntax_stays_alive() {
        let (req_tx, mut event_rx, handle) = spawn_test_engine_with_rc(TEST_SESSION_ID, None, &[]).await;

        // #6: `bg_cmd & trailing_fg` must not emit `Backgrounded` before `trailing_fg` finishes.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 1,
                command: "sleep 0.05 & echo trailing_done".to_string(),
                stdin_input: None,
            })
            .unwrap();
        let mut saw_backgrounded = false;
        let mut output = Vec::new();
        let (exit_code, exited) = loop {
            match tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
                .await
                .expect("event timeout")
                .expect("event stream open")
            {
                ShellEvent::Backgrounded { cmd_id: 1, .. } => saw_backgrounded = true,
                ShellEvent::OutputLines { cmd_id: 1, lines, .. } => {
                    output.extend(lines.into_iter().map(|l| l.text));
                }
                ShellEvent::Finished {
                    cmd_id: 1,
                    exit_code: c,
                    exited_shell,
                    ..
                } => {
                    break (c, exited_shell);
                }
                _ => {}
            }
        };
        assert!(!saw_backgrounded, "bg_cmd & trailing_fg must not emit Backgrounded");
        assert_eq!(exit_code, 0);
        assert!(!exited);
        assert!(output.iter().any(|l| l == "trailing_done"), "output={output:?}");

        // #2: parse error like `if &` must not exit the shell engine.
        let (_, code, _, exited) = run_cmd(&req_tx, &mut event_rx, 2, "if &", None).await;
        assert_ne!(code, 0);
        assert!(!exited, "syntax error must not terminate ShellEngine");

        let (lines, code, _, exited) = run_cmd(&req_tx, &mut event_rx, 3, "echo still_alive", None).await;
        assert_eq!(code, 0);
        assert!(!exited);
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), vec!["still_alive"]);

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn rc_file_with_background_command_does_not_deadlock_startup() {
        let dir = unique_rc_temp_dir("rc_bg_no_deadlock");
        let rc = dir.join("rc.sh");
        std::fs::write(&rc, "echo rc_fg_ok\nsleep 5 &\necho rc_after_bg\n").unwrap();
        let specs = vec![RcFileSpec {
            path: rc.to_string_lossy().into_owned(),
            optional: false,
        }];

        let (req_tx, mut event_rx, handle) = tokio::time::timeout(
            Duration::from_secs(3),
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &specs),
        )
        .await
        .expect("RC startup must not deadlock on background command inheriting pipe fd");

        let mut rc_lines = Vec::new();
        while let Ok(ev) = event_rx.try_recv() {
            if let ShellEvent::RcOutput { lines, .. } = ev {
                rc_lines.extend(lines.into_iter().map(|l| l.text));
            }
        }
        assert!(rc_lines.iter().any(|l| l == "rc_fg_ok"), "rc_lines={rc_lines:?}");
        assert!(rc_lines.iter().any(|l| l == "rc_after_bg"), "rc_lines={rc_lines:?}");

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn wait_finished(
        event_rx: &mut mpsc::UnboundedReceiver<ShellEvent>,
        cmd_id: u64,
    ) -> i32 {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
                .await
                .expect("wait_finished timeout")
                .expect("event stream open")
            {
                ShellEvent::Finished {
                    cmd_id: id,
                    exit_code,
                    ..
                } if id == cmd_id => return exit_code,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn subshell_exit_does_not_warn_or_kill_parent_stopped_jobs() {
        let (req_tx, mut event_rx, handle) =
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &[]).await;

        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 1,
                command: "sleep 30".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        req_tx.send(ShellRequest::PtyInput(vec![0x1a])).unwrap();
        let code = wait_finished(&mut event_rx, 1).await;
        assert_eq!(code, 128 + libc::SIGTSTP);

        // #12: subshell `(exit 7)` must return 7 immediately without warning or harming job %1.
        let (lines, code, _, exited) = run_cmd(
            &req_tx,
            &mut event_rx,
            2,
            "(exit 7; echo SHOULD_NOT_RUN); echo sub:$?",
            None,
        )
        .await;
        assert_eq!(code, 0);
        assert!(!exited);
        let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(text, vec!["sub:7"], "unexpected output: {text:?}");

        let (jobs_lines, code, _, _) = run_cmd(&req_tx, &mut event_rx, 3, "jobs", None).await;
        assert_eq!(code, 0);
        let jobs_text = jobs_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(jobs_text.contains("Stopped"), "job %1 should remain stopped: {jobs_text}");

        let _ = run_cmd(&req_tx, &mut event_rx, 4, "kill -9 %1", None).await;
        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn redirected_foreground_is_not_hijacked_and_delayed_bg_stays_tracked() {
        let (req_tx, mut event_rx, handle) =
            spawn_test_engine_with_rc(TEST_SESSION_ID, None, &[]).await;

        // #15: launch an AsyncPipe background job, then suspend a stdio-redirected fg command.
        let (_, code, _, _) = run_cmd(&req_tx, &mut event_rx, 1, "sleep 30 &", None).await;
        assert_eq!(code, 0);

        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 2,
                command: "sleep 30 </dev/null >/dev/null 2>&1".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        req_tx.send(ShellRequest::PtyInput(vec![0x1a])).unwrap();
        let code = wait_finished(&mut event_rx, 2).await;
        assert_eq!(
            code,
            128 + libc::SIGTSTP,
            "redirected fg sleep must suspend cleanly instead of being hijacked"
        );

        // #17: builtin-first compound background job must stay tracked past 150ms.
        let (_, code, _, _) = run_cmd(
            &req_tx,
            &mut event_rx,
            3,
            "{ read -t 0.3; sleep 30; } &",
            None,
        )
        .await;
        assert_eq!(code, 0);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (jobs_lines, _, _, _) = run_cmd(&req_tx, &mut event_rx, 4, "jobs", None).await;
        let jobs_text = jobs_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            jobs_text.contains("read -t 0.3"),
            "delayed bg job should remain tracked: {jobs_text}"
        );

        // #14: exec failure with redirected fds 3..=15 must not clobber err_pipe[1].
        let dir = unique_rc_temp_dir("err_pipe_fd_collision");
        let redirs: String = (3..=15)
            .map(|fd| format!("{fd}>'{}/f{fd}'", dir.display()))
            .collect::<Vec<_>>()
            .join(" ");
        let cmd = format!("/nonexistent_nvsh_probe_cmd {redirs}");
        let (_, code, _, _) = run_cmd(&req_tx, &mut event_rx, 5, &cmd, None).await;
        assert_eq!(code, 127, "missing command with redirected high fds must report 127");
        for fd in 3..=15 {
            let p = dir.join(format!("f{fd}"));
            if p.exists() {
                let bytes = std::fs::read(&p).unwrap();
                assert!(
                    bytes.is_empty(),
                    "fd {fd} leaked raw bytes from err_pipe: {bytes:?}"
                );
            }
        }

        let _ = run_cmd(&req_tx, &mut event_rx, 6, "kill -9 %1 %2 %3 2>/dev/null || true", None).await;
        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
