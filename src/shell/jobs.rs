use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::traps::{self, TrapSignal};
use brush_core::{ExecutionContext, ExecutionControlFlow, ExecutionExitCode, ExecutionResult};
use tokio::sync::{Notify, oneshot};

use crate::shell::NvshExtensions;
use crate::shell::pty::restore_termios_at_path;
use crate::shell::pty_leader::PtySessionLeader;

/// Execution lifecycle state of a single tracked child process inside a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcState {
    Running,
    Stopped(i32),
    Exited { code: i32, signal: Option<i32> },
}

/// Process tracked inside a [`NvshJob`].
#[derive(Debug, Clone)]
pub struct TrackedProc {
    pub child_id: u64,
    pub pid: i32,
    pub pgid: i32,
    pub state: ProcState,
    pub kill_armed: Arc<AtomicBool>,
}

/// Origin of a background/suspended job's stdio wiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOrigin {
    /// Started asynchronously via `cmd &` with `/dev/null` stdin and piped stdout/stderr.
    AsyncPipe,
    /// Suspended from a foreground PTY execution (`Ctrl-Z`) with stdio attached to the PTY slave.
    Pty,
}

/// Overall state of a [`NvshJob`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Stopped(i32),
    Done { exit_code: i32, signal: Option<i32> },
}

/// A single job tracked by a session's [`NvshJobTable`].
#[derive(Debug, Clone)]
pub struct NvshJob {
    pub id: usize,
    pub pgid: i32,
    pub lead_pid: i32,
    pub command: String,
    pub cmd_id: u64,
    pub origin: JobOrigin,
    pub status: JobStatus,
    pub procs: Vec<TrackedProc>,
    pub saved_termios: Option<libc::termios>,
    pub was_alt_screen: bool,
    pub nohup: bool,
}

/// Error returned when resolving a Bash-style job specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobSpecError {
    NoCurrentJob,
    NoSuchJob(String),
    Ambiguous(String),
    Terminated(usize),
}

impl std::fmt::Display for JobSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCurrentJob => f.write_str("no current job"),
            Self::NoSuchJob(spec) => write!(f, "{spec}: no such job"),
            Self::Ambiguous(spec) => write!(f, "{spec}: ambiguous job spec"),
            Self::Terminated(id) => write!(f, "job {id} has terminated"),
        }
    }
}

/// Per-session Bash-compatible job table.
#[derive(Default)]
pub struct NvshJobTable {
    jobs: Vec<NvshJob>,
    /// Most-recently-added or stopped job IDs at index 0.
    mru: Vec<usize>,
    /// Direct `child_id -> job_id` index for `ChildMonitor` updates.
    child_to_job: HashMap<u64, usize>,
    /// Target `(job_id, cmd_id)` receiving Idle PTY output when a PTY-attached job runs via `bg`.
    pty_bg_target: Option<(usize, u64)>,
}

impl NvshJobTable {
    /// Clean a raw command string into Bash's canonical stored job command label.
    pub fn clean_command_label(raw: &str) -> String {
        let trimmed = raw.trim();
        if let Some(before) = trimmed.strip_suffix('&')
            && !before.ends_with('&')
            && !ends_with_odd_backslashes(before)
        {
            return before.trim_end().to_string();
        }
        trimmed.to_string()
    }

    fn next_job_id(&self) -> usize {
        (1usize..)
            .find(|candidate| !self.jobs.iter().any(|j| j.id == *candidate))
            .unwrap_or(1)
    }

    fn promote_mru(&mut self, job_id: usize) {
        self.mru.retain(|&id| id != job_id);
        self.mru.insert(0, job_id);
    }

    fn demote_running_on_bg(&mut self, job_id: usize) {
        self.mru.retain(|&id| id != job_id);
        // Place resumed `bg` job after any currently-running jobs at the front so another
        // existing running/stopped job takes `+` first when present (matching Bash).
        let insert_pos = self
            .mru
            .iter()
            .position(|&id| {
                self.jobs
                    .iter()
                    .find(|j| j.id == id)
                    .is_some_and(|j| matches!(j.status, JobStatus::Done { .. }))
            })
            .unwrap_or(self.mru.len());
        self.mru.insert(insert_pos, job_id);
    }

    /// Insert a new job into the table, returning its assigned 1-based job ID.
    #[allow(clippy::too_many_arguments)]
    pub fn add_job(
        &mut self,
        pgid: i32,
        lead_pid: i32,
        command: String,
        cmd_id: u64,
        origin: JobOrigin,
        status: JobStatus,
        procs: Vec<TrackedProc>,
        saved_termios: Option<libc::termios>,
        was_alt_screen: bool,
    ) -> usize {
        let id = self.next_job_id();
        for proc in &procs {
            self.child_to_job.insert(proc.child_id, id);
        }
        self.jobs.push(NvshJob {
            id,
            pgid,
            lead_pid,
            command: Self::clean_command_label(&command),
            cmd_id,
            origin,
            status,
            procs,
            saved_termios,
            was_alt_screen,
            nohup: false,
        });
        self.jobs.sort_by_key(|j| j.id);
        self.promote_mru(id);
        id
    }

    /// Attach a spawned external process to an existing job (used by `cmd &` async tasks).
    pub fn attach_proc(&mut self, job_id: usize, proc: TrackedProc) {
        self.child_to_job.insert(proc.child_id, job_id);
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == job_id) {
            if job.lead_pid <= 0 {
                job.lead_pid = proc.pid;
            }
            if job.pgid <= 0 {
                job.pgid = if proc.pgid > 0 { proc.pgid } else { proc.pid };
            }
            job.procs.push(proc);
            if matches!(job.status, JobStatus::Done { .. }) {
                job.status = JobStatus::Running;
            }
        }
    }

    /// Borrow a job by 1-based job ID.
    pub fn get(&self, job_id: usize) -> Option<&NvshJob> {
        self.jobs.iter().find(|j| j.id == job_id)
    }

    /// Mutably borrow a job by 1-based job ID.
    pub fn get_mut(&mut self, job_id: usize) -> Option<&mut NvshJob> {
        self.jobs.iter_mut().find(|j| j.id == job_id)
    }

    /// Return all jobs in ascending job ID order.
    pub fn jobs(&self) -> &[NvshJob] {
        &self.jobs
    }

    /// Return whether any job is currently Running or Stopped.
    pub fn has_live_jobs(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| !matches!(j.status, JobStatus::Done { .. }))
    }

    /// Return `(job_id, cmd_id, still_running)` for Idle PTY background draining.
    pub fn pty_bg_drain_target(&self) -> Option<(usize, u64, bool)> {
        if let Some((job_id, cmd_id)) = self.pty_bg_target {
            let running = self
                .get(job_id)
                .is_some_and(|j| matches!(j.status, JobStatus::Running));
            return Some((job_id, cmd_id, running));
        }
        self.jobs
            .iter()
            .find(|j| j.origin == JobOrigin::Pty && matches!(j.status, JobStatus::Running))
            .map(|j| (j.id, j.cmd_id, true))
    }

    /// Clear `pty_bg_target` once final Idle PTY bytes for `job_id` have been drained.
    pub fn finish_pty_bg_drain(&mut self, job_id: usize) {
        if self.pty_bg_target.is_some_and(|(id, _)| id == job_id) {
            self.pty_bg_target = self
                .jobs
                .iter()
                .find(|j| {
                    j.id != job_id
                        && j.origin == JobOrigin::Pty
                        && matches!(j.status, JobStatus::Running)
                })
                .map(|j| (j.id, j.cmd_id));
        }
    }

    /// Record that a tracked child process stopped with `sig`.
    pub fn mark_proc_stopped(&mut self, child_id: u64, sig: i32) -> Option<usize> {
        let job_id = *self.child_to_job.get(&child_id)?;
        let became_stopped = if let Some(job) = self.jobs.iter_mut().find(|j| j.id == job_id) {
            for proc in &mut job.procs {
                if proc.child_id == child_id {
                    proc.state = ProcState::Stopped(sig);
                }
            }
            let all_live_stopped = job
                .procs
                .iter()
                .all(|p| !matches!(p.state, ProcState::Running))
                && job
                    .procs
                    .iter()
                    .any(|p| matches!(p.state, ProcState::Stopped(_)));
            if all_live_stopped {
                job.status = JobStatus::Stopped(sig);
            }
            all_live_stopped
        } else {
            false
        };
        if became_stopped {
            self.promote_mru(job_id);
        }
        Some(job_id)
    }

    /// Record that a tracked child process exited.
    pub fn mark_proc_exited(
        &mut self,
        child_id: u64,
        code: i32,
        signal: Option<i32>,
    ) -> Option<usize> {
        let job_id = *self.child_to_job.get(&child_id)?;
        let job = self.jobs.iter_mut().find(|j| j.id == job_id)?;
        for proc in &mut job.procs {
            if proc.child_id == child_id {
                proc.state = ProcState::Exited { code, signal };
            }
        }
        let all_exited = job
            .procs
            .iter()
            .all(|p| matches!(p.state, ProcState::Exited { .. }));
        if all_exited {
            job.status = JobStatus::Done {
                exit_code: code,
                signal,
            };
        } else if !job
            .procs
            .iter()
            .any(|p| matches!(p.state, ProcState::Running))
            && let Some(sig) = job.procs.iter().find_map(|p| match p.state {
                ProcState::Stopped(s) => Some(s),
                _ => None,
            })
        {
            job.status = JobStatus::Stopped(sig);
        }
        Some(job_id)
    }

    /// Mark a job as `Running` (e.g. via `bg` or `kill -CONT`), returning `(pgid, was_stopped)`.
    pub fn mark_job_running(&mut self, job_id: usize, from_bg: bool) -> Option<(i32, bool)> {
        let (pgid, was_stopped, origin, cmd_id) = {
            let job = self.jobs.iter_mut().find(|j| j.id == job_id)?;
            let was_stopped = matches!(job.status, JobStatus::Stopped(_));
            job.status = JobStatus::Running;
            for proc in &mut job.procs {
                if matches!(proc.state, ProcState::Stopped(_)) {
                    proc.state = ProcState::Running;
                }
            }
            (job.pgid, was_stopped, job.origin, job.cmd_id)
        };
        if from_bg {
            self.demote_running_on_bg(job_id);
            if origin == JobOrigin::Pty {
                self.pty_bg_target = Some((job_id, cmd_id));
            }
        }
        Some((pgid, was_stopped))
    }

    /// Remove a job completely from the table.
    pub fn remove_job(&mut self, job_id: usize) -> Option<NvshJob> {
        let idx = self.jobs.iter().position(|j| j.id == job_id)?;
        let job = self.jobs.remove(idx);
        for proc in &job.procs {
            self.child_to_job.remove(&proc.child_id);
        }
        self.mru.retain(|&id| id != job_id);
        if self.pty_bg_target.is_some_and(|(id, _)| id == job_id) {
            self.pty_bg_target = None;
        }
        Some(job)
    }

    /// Compute `(current_job_id (+), prev_job_id (-))` following Bash priority rules:
    /// stopped jobs always rank ahead of running/done jobs, ordered by most-recent use.
    pub fn annotations(&self) -> (Option<usize>, Option<usize>) {
        let mut ordered = Vec::with_capacity(self.jobs.len());
        for &id in &self.mru {
            if let Some(job) = self.get(id)
                && matches!(job.status, JobStatus::Stopped(_))
            {
                ordered.push(id);
            }
        }
        for &id in &self.mru {
            if let Some(job) = self.get(id)
                && !matches!(job.status, JobStatus::Stopped(_))
            {
                ordered.push(id);
            }
        }
        for job in &self.jobs {
            if !ordered.contains(&job.id) {
                ordered.push(job.id);
            }
        }
        (ordered.first().copied(), ordered.get(1).copied())
    }

    /// Resolve a Bash job spec (`%`, `%+`, `%%`, `%-`, `%N`, `%prefix`, `%?substr`).
    pub fn resolve_spec(&self, spec: &str, include_done: bool) -> Result<usize, JobSpecError> {
        let (cur, prev) = self.annotations();
        let candidates = |job: &NvshJob| -> bool {
            include_done || !matches!(job.status, JobStatus::Done { .. })
        };

        if let Some(rest) = spec.strip_prefix('%') {
            match rest {
                "" | "%" | "+" => cur
                    .filter(|id| self.get(*id).is_some_and(candidates))
                    .ok_or_else(|| JobSpecError::NoSuchJob(spec.to_string())),
                "-" => prev
                    .filter(|id| self.get(*id).is_some_and(candidates))
                    .ok_or_else(|| JobSpecError::NoSuchJob(spec.to_string())),
                s if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                    let Ok(id) = s.parse::<usize>() else {
                        return Err(JobSpecError::NoSuchJob(spec.to_string()));
                    };
                    let Some(job) = self.get(id) else {
                        return Err(JobSpecError::NoSuchJob(spec.to_string()));
                    };
                    if !include_done && matches!(job.status, JobStatus::Done { .. }) {
                        return Err(JobSpecError::Terminated(id));
                    }
                    Ok(id)
                }
                s if s.starts_with('?') => {
                    let needle = &s[1..];
                    if needle.is_empty() {
                        return Err(JobSpecError::NoSuchJob(spec.to_string()));
                    }
                    let matches: Vec<usize> = self
                        .jobs
                        .iter()
                        .filter(|j| candidates(j) && j.command.contains(needle))
                        .map(|j| j.id)
                        .collect();
                    match matches.as_slice() {
                        [] => Err(JobSpecError::NoSuchJob(spec.to_string())),
                        [id] => Ok(*id),
                        _ => Err(JobSpecError::Ambiguous(spec.to_string())),
                    }
                }
                prefix => {
                    let matches: Vec<usize> = self
                        .jobs
                        .iter()
                        .filter(|j| candidates(j) && j.command.starts_with(prefix))
                        .map(|j| j.id)
                        .collect();
                    match matches.as_slice() {
                        [] => Err(JobSpecError::NoSuchJob(spec.to_string())),
                        [id] => Ok(*id),
                        _ => Err(JobSpecError::Ambiguous(spec.to_string())),
                    }
                }
            }
        } else {
            let matches: Vec<usize> = self
                .jobs
                .iter()
                .filter(|j| candidates(j) && j.command.starts_with(spec))
                .map(|j| j.id)
                .collect();
            match matches.as_slice() {
                [] => Err(JobSpecError::NoSuchJob(spec.to_string())),
                [id] => Ok(*id),
                _ => Err(JobSpecError::Ambiguous(spec.to_string())),
            }
        }
    }

    /// Resolve `Option<&str>` job spec, defaulting to the current (`+`) job when `None`.
    pub fn resolve_optional_spec(
        &self,
        spec: Option<&str>,
        include_done: bool,
    ) -> Result<usize, JobSpecError> {
        match spec {
            Some(s) => self.resolve_spec(s, include_done),
            None => {
                let (cur, _) = self.annotations();
                let Some(id) = cur else {
                    return Err(JobSpecError::NoCurrentJob);
                };
                if !include_done
                    && self
                        .get(id)
                        .is_some_and(|j| matches!(j.status, JobStatus::Done { .. }))
                {
                    return Err(JobSpecError::Terminated(id));
                }
                Ok(id)
            }
        }
    }

    /// Format one job entry in standard Bash `jobs` / `jobs -l` style.
    /// Return all job IDs currently tracked in ascending order.
    pub fn job_ids(&self) -> Vec<usize> {
        self.jobs.iter().map(|j| j.id).collect()
    }

    /// Return whether any tracked job is currently in `Stopped` state.
    pub fn has_stopped_jobs(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| matches!(j.status, JobStatus::Stopped(_)))
    }

    /// Set the `nohup` flag (`disown -h`) on a tracked job.
    pub fn set_nohup(&mut self, job_id: usize, nohup: bool) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == job_id) {
            job.nohup = nohup;
        }
    }

    /// Resolve a target string that is either a `%spec` or a numeric PID to a tracked job ID.
    pub fn resolve_pid_or_spec(&self, target: &str, include_done: bool) -> Result<usize, JobSpecError> {
        if target.starts_with('%') {
            return self.resolve_spec(target, include_done);
        }
        if let Ok(pid) = target.parse::<i32>()
            && let Some(job) = self
                .jobs
                .iter()
                .find(|j| j.lead_pid == pid || j.procs.iter().any(|p| p.pid == pid))
        {
            if !include_done && matches!(job.status, JobStatus::Done { .. }) {
                return Err(JobSpecError::Terminated(job.id));
            }
            return Ok(job.id);
        }
        Err(JobSpecError::NoSuchJob(target.to_string()))
    }

    pub fn format_job_line(&self, job: &NvshJob, include_pid: bool) -> String {
        let (cur, prev) = self.annotations();
        let ann = if cur == Some(job.id) {
            '+'
        } else if prev == Some(job.id) {
            '-'
        } else {
            ' '
        };
        let status_text = format_status_text(job.status);
        let cmd_display = if matches!(job.status, JobStatus::Running) {
            format!("{} &", job.command)
        } else {
            job.command.clone()
        };
        if include_pid {
            format!(
                "[{}]{} {:>5} {:<24}{}",
                job.id, ann, job.lead_pid, status_text, cmd_display
            )
        } else {
            format!("[{}]{}  {:<24}{}", job.id, ann, status_text, cmd_display)
        }
    }

    /// Format and remove all completed (`Done`) jobs so they are reported exactly once.
    pub fn take_done_notifications(&mut self) -> Vec<String> {
        let done_ids: Vec<usize> = self
            .jobs
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Done { .. }))
            .map(|j| j.id)
            .collect();
        let mut lines = Vec::with_capacity(done_ids.len());
        for id in &done_ids {
            if let Some(job) = self.get(*id) {
                lines.push(self.format_job_line(job, false));
            }
        }
        for id in done_ids {
            self.remove_job(id);
        }
        lines
    }
}

fn ends_with_odd_backslashes(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn format_status_text(status: JobStatus) -> String {
    match status {
        JobStatus::Running => "Running".to_string(),
        JobStatus::Stopped(sig) => {
            if sig == libc::SIGTSTP {
                "Stopped".to_string()
            } else {
                format!("Stopped({})", signal_short_name(sig))
            }
        }
        JobStatus::Done { exit_code, signal } => match signal {
            Some(s) if s == libc::SIGTERM => "Terminated".to_string(),
            Some(s) if s == libc::SIGKILL => "Killed".to_string(),
            Some(s) if s == libc::SIGHUP => "Hangup".to_string(),
            Some(s) if s == libc::SIGINT => "Interrupt".to_string(),
            Some(s) => format!("Signal {s}"),
            None if exit_code == 0 => "Done".to_string(),
            None => format!("Done({exit_code})"),
        },
    }
}

fn signal_short_name(sig: i32) -> &'static str {
    if sig == libc::SIGSTOP {
        "SIGSTOP"
    } else if sig == libc::SIGTTIN {
        "SIGTTIN"
    } else if sig == libc::SIGTTOU {
        "SIGTTOU"
    } else {
        "SIGTSTP"
    }
}

/// Shared per-session job control state accessed by `ShellEngine`, `ChildMonitor`, and builtins.
pub struct SharedJobState {
    pub table: Mutex<NvshJobTable>,
    pub notify: Notify,
    pub leader: Arc<Mutex<Option<PtySessionLeader>>>,
    pub active_pgid: Arc<AtomicI32>,
    pub slave_path: Option<PathBuf>,
    pub resume_alt_screen: Arc<AtomicBool>,
    pub next_child_id: AtomicU64,
    /// Tracks children spawned during the currently executing foreground command (`execute_command`).
    pub fg_tracker: Mutex<Option<Arc<Mutex<FgCommandTracker>>>>,
    /// Job ID when `fg` itself was stopped again by `Ctrl-Z` in the current `execute_command`.
    pub fg_suspended_job: AtomicU64,
    /// PID of the most recently launched background job (`$!`).
    pub last_bg_pid: AtomicI32,
    /// Tracks whether `exit` already warned once about stopped jobs.
    pub warned_stopped_exit: AtomicBool,
}

impl SharedJobState {
    pub fn alloc_child_id(&self) -> u64 {
        self.next_child_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn pty_fg_lock(&self) -> std::sync::MutexGuard<'_, Option<PtySessionLeader>> {
        self.leader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn table_lock(&self) -> std::sync::MutexGuard<'_, NvshJobTable> {
        self.table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Tracks processes spawned by the currently running foreground `execute_command`.
pub struct FgCommandTracker {
    pub procs: Vec<TrackedProc>,
    pub stopped_tx: Option<oneshot::Sender<i32>>,
    pub parked: bool,
}

impl FgCommandTracker {
    pub fn new(stopped_tx: oneshot::Sender<i32>) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            procs: Vec::new(),
            stopped_tx: Some(stopped_tx),
            parked: false,
        }))
    }

    pub fn disarm_all(&self) {
        for proc in &self.procs {
            proc.kill_armed.store(false, Ordering::Release);
        }
    }
}

// ============================================================================
// Builtin: jobs [-l|-p|-r|-s] [%spec...]
// ============================================================================

#[derive(Default)]
pub struct NvshJobsCommand {
    long_pids: bool,
    pids_only: bool,
    running_only: bool,
    stopped_only: bool,
    specs: Vec<String>,
}

impl ParseArgs for NvshJobsCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [-lprs] [jobspec ...]\n"),
            _ => format!("{name} - Display status of jobs.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut cmd = Self::default();
        let mut end_opts = false;
        for arg in invocation.into_args() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                for ch in s[1..].chars() {
                    match ch {
                        'l' => cmd.long_pids = true,
                        'p' => cmd.pids_only = true,
                        'r' => cmd.running_only = true,
                        's' => cmd.stopped_only = true,
                        _ => {
                            return Err(UsageError::new(format!(
                                "jobs: -{ch}: invalid option"
                            )));
                        }
                    }
                }
            } else {
                cmd.specs.push(s);
            }
        }
        Ok(cmd)
    }
}

impl Builtin<NvshExtensions> for NvshJobsCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(ref shared) = context.shell.process_launcher().jobs else {
            return Ok(ExecutionResult::success());
        };
        let mut stdout = context.stdout();
        let mut stderr = context.stderr();
        let mut table = shared.table_lock();
        let mut exit_code = 0u8;

        let target_ids: Vec<usize> = if self.specs.is_empty() {
            table.jobs().iter().map(|j| j.id).collect()
        } else {
            let mut ids = Vec::with_capacity(self.specs.len());
            for spec in &self.specs {
                match table.resolve_spec(spec, true) {
                    Ok(id) => ids.push(id),
                    Err(err) => {
                        let _ = writeln!(stderr, "{}: {err}", context.command_name);
                        exit_code = 1;
                    }
                }
            }
            ids
        };

        let mut displayed_done = Vec::new();
        for id in target_ids {
            let Some(job) = table.get(id) else {
                continue;
            };
            if self.running_only && !matches!(job.status, JobStatus::Running) {
                continue;
            }
            if self.stopped_only && !matches!(job.status, JobStatus::Stopped(_)) {
                continue;
            }
            if self.pids_only {
                let _ = writeln!(stdout, "{}", job.pgid);
            } else {
                let line = table.format_job_line(job, self.long_pids);
                let _ = writeln!(stdout, "{line}");
                if matches!(job.status, JobStatus::Done { .. }) {
                    displayed_done.push(id);
                }
            }
        }
        for id in displayed_done {
            table.remove_job(id);
        }
        let _ = stdout.flush();
        Ok(ExecutionResult::new(exit_code))
    }
}

// ============================================================================
// Builtin: bg [%spec...]
// ============================================================================

#[derive(Default)]
pub struct NvshBgCommand {
    specs: Vec<String>,
}

impl ParseArgs for NvshBgCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [job_spec ...]\n"),
            _ => format!("{name} - Move jobs to the background.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut specs = Vec::new();
        let mut end_opts = false;
        for arg in invocation.into_args() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                return Err(UsageError::new(format!("bg: {s}: invalid option")));
            }
            specs.push(s);
        }
        Ok(Self { specs })
    }
}

impl Builtin<NvshExtensions> for NvshBgCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(ref shared) = context.shell.process_launcher().jobs else {
            let _ = writeln!(context.stderr(), "{}: no job control", context.command_name);
            return Ok(ExecutionResult::general_error());
        };
        let mut stdout = context.stdout();
        let mut stderr = context.stderr();

        let specs: Vec<Option<String>> = if self.specs.is_empty() {
            vec![None]
        } else {
            self.specs.into_iter().map(Some).collect()
        };

        let mut exit_code = 0u8;
        for spec in specs {
            let resolved = {
                let mut table = shared.table_lock();
                match table.resolve_optional_spec(spec.as_deref(), false) {
                    Ok(job_id) => {
                        let (cur, prev) = table.annotations();
                        let ann = if cur == Some(job_id) {
                            '+'
                        } else if prev == Some(job_id) {
                            '-'
                        } else {
                            ' '
                        };
                        let cmd = table
                            .get(job_id)
                            .map(|j| j.command.clone())
                            .unwrap_or_default();
                        let (pgid, was_stopped) = table
                            .mark_job_running(job_id, true)
                            .unwrap_or((0, false));
                        Ok((job_id, ann, cmd, pgid, was_stopped))
                    }
                    Err(err) => Err(err),
                }
            };

            match resolved {
                Ok((job_id, ann, cmd, pgid, was_stopped)) => {
                    if !was_stopped {
                        let _ = writeln!(
                            stderr,
                            "{}: job {job_id} already in background",
                            context.command_name
                        );
                    } else {
                        let _ = writeln!(stdout, "[{job_id}]{ann} {cmd} &");
                        let _ = stdout.flush();
                    }
                    if pgid > 0 {
                        unsafe {
                            libc::kill(-pgid, libc::SIGCONT);
                        }
                    }
                    shared.notify.notify_waiters();
                }
                Err(err) => {
                    let _ = writeln!(stderr, "{}: {err}", context.command_name);
                    exit_code = 1;
                }
            }
        }
        Ok(ExecutionResult::new(exit_code))
    }
}

// ============================================================================
// Builtin: fg [%spec]
// ============================================================================

#[derive(Default)]
pub struct NvshFgCommand {
    spec: Option<String>,
}

impl ParseArgs for NvshFgCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [job_spec]\n"),
            _ => format!("{name} - Move job to the foreground.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut spec = None;
        let mut end_opts = false;
        for arg in invocation.into_args() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                return Err(UsageError::new(format!("fg: {s}: invalid option")));
            }
            if spec.is_none() {
                spec = Some(s);
            } else {
                return Err(UsageError::new("fg: too many arguments"));
            }
        }
        Ok(Self { spec })
    }
}

impl Builtin<NvshExtensions> for NvshFgCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(ref shared) = context.shell.process_launcher().jobs else {
            let _ = writeln!(context.stderr(), "{}: no job control", context.command_name);
            return Ok(ExecutionResult::general_error());
        };
        let mut stdout = context.stdout();
        let mut stderr = context.stderr();

        let job_info = {
            let mut table = shared.table_lock();
            match table.resolve_optional_spec(self.spec.as_deref(), false) {
                Ok(job_id) => {
                    let job = table.get(job_id).expect("resolved job present");
                    let info = (
                        job.id,
                        job.pgid,
                        job.command.clone(),
                        job.origin,
                        job.saved_termios,
                        job.was_alt_screen,
                    );
                    table.mark_job_running(job_id, false);
                    Ok(info)
                }
                Err(JobSpecError::Terminated(id)) => {
                    table.remove_job(id);
                    Err(JobSpecError::Terminated(id))
                }
                Err(err) => Err(err),
            }
        };

        let (job_id, pgid, command, origin, saved_termios, was_alt_screen) = match job_info {
            Ok(info) => info,
            Err(err) => {
                let _ = writeln!(stderr, "{}: {err}", context.command_name);
                return Ok(ExecutionResult::general_error());
            }
        };

        let _ = writeln!(stdout, "{command}");
        let _ = stdout.flush();

        if origin == JobOrigin::Pty {
            if let Some(ref termios) = saved_termios {
                restore_termios_at_path(shared.slave_path.as_ref(), termios);
            }
            if was_alt_screen {
                shared.resume_alt_screen.store(true, Ordering::Release);
            }
        }

        let fg_res = {
            let guard = shared.pty_fg_lock();
            match guard.as_ref() {
                Some(leader) => leader.set_foreground(pgid),
                None => Err(io::Error::from_raw_os_error(libc::ESRCH)),
            }
        };
        if let Err(err) = fg_res {
            // Check whether the child exited in the small window right before set_foreground.
            let mut table = shared.table_lock();
            if let Some(job) = table.get(job_id)
                && let JobStatus::Done { exit_code, .. } = job.status
            {
                table.remove_job(job_id);
                return Ok(ExecutionResult::new((exit_code & 0xff) as u8));
            }
            let _ = writeln!(stderr, "{}: {err}", context.command_name);
            return Ok(ExecutionResult::general_error());
        }

        shared.active_pgid.store(pgid, Ordering::Relaxed);
        unsafe {
            libc::kill(-pgid, libc::SIGCONT);
        }

        enum FgOutcome {
            Completed(i32),
            Stopped(i32),
        }

        let outcome = loop {
            let notified = shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut table = shared.table_lock();
                if let Some(job) = table.get(job_id) {
                    match job.status {
                        JobStatus::Done { exit_code, .. } => {
                            table.remove_job(job_id);
                            break FgOutcome::Completed(exit_code);
                        }
                        JobStatus::Stopped(sig) => {
                            break FgOutcome::Stopped(sig);
                        }
                        JobStatus::Running => {}
                    }
                } else {
                    break FgOutcome::Completed(0);
                }
            }
            notified.await;
        };

        shared.active_pgid.store(0, Ordering::Relaxed);

        match outcome {
            FgOutcome::Completed(exit_code) => {
                Ok(ExecutionResult::new((exit_code & 0xff) as u8))
            }
            FgOutcome::Stopped(sig) => {
                shared
                    .fg_suspended_job
                    .store(job_id as u64, Ordering::Release);
                let line = {
                    let table = shared.table_lock();
                    table.get(job_id).map(|j| table.format_job_line(j, false))
                };
                if let Some(line) = line {
                    let _ = writeln!(stderr, "\r{line}");
                    let _ = stderr.flush();
                }
                Ok(ExecutionResult::new(((128 + sig) & 0xff) as u8))
            }
        }
    }
}

// ============================================================================
// Builtin: kill [-s SIG | -n NUM | -SIG | -l [arg...]] [%spec | pid]...
// ============================================================================

pub struct NvshKillCommand {
    list_signals: bool,
    signal: i32,
    signal_set: bool,
    targets: Vec<String>,
    list_args: Vec<String>,
}

impl ParseArgs for NvshKillCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => {
                format!("{name}: {name} [-s sigspec | -n signum | -sigspec] pid | jobspec ... or {name} -l [sigspec]\n")
            }
            _ => format!("{name} - Send a signal to a job or process.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let args: Vec<String> = invocation.into_args().into_iter().map(String::from).collect();
        let mut list_signals = false;
        let mut signal = libc::SIGTERM;
        let mut signal_set = false;
        let mut targets = Vec::new();
        let mut list_args = Vec::new();
        let mut end_opts = false;
        let mut i = 0;

        while i < args.len() {
            let arg = &args[i];
            if !end_opts && arg == "--" {
                end_opts = true;
                i += 1;
                continue;
            }
            if list_signals {
                list_args.push(arg.clone());
                i += 1;
                continue;
            }
            if !end_opts && targets.is_empty() && arg.starts_with('-') && arg.len() > 1 {
                if arg == "-l" || arg == "-L" {
                    list_signals = true;
                    i += 1;
                    continue;
                }
                if arg == "-s" {
                    i += 1;
                    let sig_str = args.get(i).ok_or_else(|| {
                        UsageError::new("kill: -s: option requires an argument")
                    })?;
                    signal = parse_signal_spec(sig_str)?;
                    signal_set = true;
                    i += 1;
                    continue;
                }
                if arg == "-n" {
                    i += 1;
                    let sig_str = args.get(i).ok_or_else(|| {
                        UsageError::new("kill: -n: option requires an argument")
                    })?;
                    signal = parse_signal_num(sig_str)?;
                    signal_set = true;
                    i += 1;
                    continue;
                }
                if let Some(rest) = arg.strip_prefix("-s") {
                    signal = parse_signal_spec(rest)?;
                    signal_set = true;
                    i += 1;
                    continue;
                }
                if let Some(rest) = arg.strip_prefix("-n") {
                    signal = parse_signal_num(rest)?;
                    signal_set = true;
                    i += 1;
                    continue;
                }
                if !signal_set {
                    let sig_spec = &arg[1..];
                    signal = parse_signal_spec(sig_spec)?;
                    signal_set = true;
                    i += 1;
                    continue;
                }
            }
            targets.push(arg.clone());
            i += 1;
        }

        if !list_signals && targets.is_empty() {
            return Err(UsageError::new(
                "kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]",
            ));
        }

        Ok(Self {
            list_signals,
            signal,
            signal_set,
            targets,
            list_args,
        })
    }
}

fn parse_signal_num(s: &str) -> Result<i32, UsageError> {
    let n = s
        .parse::<i32>()
        .map_err(|_| UsageError::new(format!("kill: {s}: invalid signal specification")))?;
    if n == 0 {
        return Ok(0);
    }
    TrapSignal::try_from(n)
        .ok()
        .and_then(|t| i32::try_from(t).ok())
        .filter(|&num| num > 0)
        .ok_or_else(|| UsageError::new(format!("kill: {s}: invalid signal specification")))
}

fn parse_signal_spec(s: &str) -> Result<i32, UsageError> {
    if let Ok(n) = s.parse::<i32>() {
        return parse_signal_num(s).map(|_| n);
    }
    TrapSignal::try_from(s)
        .ok()
        .and_then(|t| match t {
            TrapSignal::Signal(_) => i32::try_from(t).ok(),
            _ => None,
        })
        .ok_or_else(|| UsageError::new(format!("kill: {s}: invalid signal specification")))
}

impl Builtin<NvshExtensions> for NvshKillCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.list_signals {
            return print_signals(&context, &self.list_args);
        }

        let _ = self.signal_set;
        let mut stderr = context.stderr();
        let mut exit_code = 0u8;

        for target in &self.targets {
            if target.starts_with('%') {
                let Some(ref shared) = context.shell.process_launcher().jobs else {
                    let _ = writeln!(stderr, "{}: {}: no such job", context.command_name, target);
                    exit_code = 1;
                    continue;
                };
                let resolved = {
                    let mut table = shared.table_lock();
                    match table.resolve_spec(target, false) {
                        Ok(id) => {
                            let job = table.get(id).expect("resolved job");
                            let pgid = job.pgid;
                            let was_stopped = matches!(job.status, JobStatus::Stopped(_));
                            if self.signal == libc::SIGCONT {
                                table.mark_job_running(id, false);
                            }
                            Ok((pgid, was_stopped))
                        }
                        Err(err) => Err(err),
                    }
                };
                match resolved {
                    Ok((pgid, was_stopped)) => {
                        let rc = unsafe { libc::kill(-pgid, self.signal) };
                        if rc != 0 {
                            let err = io::Error::last_os_error();
                            let _ = writeln!(stderr, "{}: ({pgid}) - {err}", context.command_name);
                            exit_code = 1;
                        } else {
                            if was_stopped
                                && (self.signal == libc::SIGTERM || self.signal == libc::SIGHUP)
                            {
                                unsafe {
                                    libc::kill(-pgid, libc::SIGCONT);
                                }
                            }
                            if self.signal == libc::SIGCONT {
                                shared.notify.notify_waiters();
                            }
                        }
                    }
                    Err(err) => {
                        let _ = writeln!(stderr, "{}: {err}", context.command_name);
                        exit_code = 1;
                    }
                }
            } else {
                let Ok(pid) = target.parse::<libc::pid_t>() else {
                    let _ = writeln!(
                        stderr,
                        "{}: {}: arguments must be process or job IDs",
                        context.command_name, target
                    );
                    exit_code = 1;
                    continue;
                };
                let rc = unsafe { libc::kill(pid, self.signal) };
                if rc != 0 {
                    let err = io::Error::last_os_error();
                    let _ = writeln!(stderr, "{}: ({pid}) - {err}", context.command_name);
                    exit_code = 1;
                }
            }
        }

        Ok(ExecutionResult::new(exit_code))
    }
}

fn print_signals(
    context: &ExecutionContext<'_, NvshExtensions>,
    signals: &[String],
) -> Result<ExecutionResult, brush_core::Error> {
    let mut stdout = context.stdout();
    let mut stderr = context.stderr();
    if signals.is_empty() {
        traps::format_signals(
            &mut stdout,
            TrapSignal::iterator().filter(|s| !matches!(s, TrapSignal::Exit)),
        )?;
        writeln!(stdout)?;
        return Ok(ExecutionResult::success());
    }

    let mut exit_code = ExecutionResult::success();
    for s in signals {
        if let Ok(mut n) = s.parse::<i32>() {
            if n > 128 {
                n -= 128;
            }
            match TrapSignal::try_from(n) {
                Ok(sig) => {
                    let name = sig.as_str().strip_prefix("SIG").unwrap_or(sig.as_str());
                    writeln!(stdout, "{name}")?;
                }
                Err(_) => {
                    writeln!(stderr, "{}: {s}: invalid signal specification", context.command_name)?;
                    exit_code = ExecutionExitCode::GeneralError.into();
                }
            }
        } else {
            match TrapSignal::try_from(s.as_str())
                .ok()
                .and_then(|sig| i32::try_from(sig).ok())
            {
                Some(num) => writeln!(stdout, "{num}")?,
                None => {
                    writeln!(stderr, "{}: {s}: invalid signal specification", context.command_name)?;
                    exit_code = ExecutionExitCode::GeneralError.into();
                }
            }
        }
    }
    Ok(exit_code)
}

// ============================================================================
// Builtin: wait [-n] [pid|%spec...]
// ============================================================================

#[derive(Default)]
pub struct NvshWaitCommand {
    wait_next: bool,
    targets: Vec<String>,
}

impl ParseArgs for NvshWaitCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [-n] [id ...]\n"),
            _ => format!("{name} - Wait for job completion and return exit status.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut cmd = Self::default();
        let mut end_opts = false;
        for arg in invocation.into_args() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s == "-n" {
                cmd.wait_next = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                return Err(UsageError::new(format!("wait: {s}: invalid option")));
            }
            cmd.targets.push(s);
        }
        Ok(cmd)
    }
}

impl Builtin<NvshExtensions> for NvshWaitCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(ref shared) = context.shell.process_launcher().jobs else {
            return Ok(ExecutionResult::new(0));
        };
        let mut stderr = context.stderr();

        let status_to_code = |status: JobStatus| -> u8 {
            match status {
                JobStatus::Done {
                    signal: Some(sig), ..
                } => ((128 + sig) & 0xff) as u8,
                JobStatus::Done {
                    exit_code,
                    signal: None,
                } => (exit_code & 0xff) as u8,
                _ => 0,
            }
        };

        if self.wait_next && self.targets.is_empty() {
            loop {
                let notified = shared.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let (done_job, any_live) = {
                    let mut table = shared.table_lock();
                    let mut done = None;
                    let mut live = false;
                    for id in table.job_ids() {
                        if let Some(j) = table.get(id) {
                            match j.status {
                                JobStatus::Done { .. } => {
                                    done = Some((id, j.status));
                                    break;
                                }
                                JobStatus::Running => live = true,
                                JobStatus::Stopped(_) => {}
                            }
                        }
                    }
                    if let Some((id, _)) = done {
                        table.remove_job(id);
                    }
                    (done, live)
                };
                if let Some((_, st)) = done_job {
                    return Ok(ExecutionResult::new(status_to_code(st)));
                }
                if !any_live {
                    return Ok(ExecutionResult::new(127));
                }
                notified.await;
            }
        }

        let target_ids: Vec<Option<usize>> = if self.targets.is_empty() {
            let table = shared.table_lock();
            table
                .job_ids()
                .into_iter()
                .filter(|&id| {
                    table
                        .get(id)
                        .is_some_and(|j| !matches!(j.status, JobStatus::Stopped(_)))
                })
                .map(Some)
                .collect()
        } else {
            let mut ids = Vec::with_capacity(self.targets.len());
            let table = shared.table_lock();
            for target in &self.targets {
                match table.resolve_pid_or_spec(target, true) {
                    Ok(id) => ids.push(Some(id)),
                    Err(err) => {
                        if target.starts_with('%') {
                            let _ = writeln!(stderr, "{}: {err}", context.command_name);
                        }
                        ids.push(None);
                    }
                }
            }
            ids
        };

        let mut last_code = 0u8;
        for entry in target_ids {
            let Some(id) = entry else {
                last_code = 127;
                continue;
            };
            loop {
                let notified = shared.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let outcome = {
                    let mut table = shared.table_lock();
                    match table.get(id).map(|j| j.status) {
                        None => Some(None),
                        Some(st @ JobStatus::Done { .. }) => {
                            table.remove_job(id);
                            Some(Some(st))
                        }
                        Some(JobStatus::Stopped(_)) => Some(None),
                        Some(JobStatus::Running) => None,
                    }
                };
                if let Some(opt_st) = outcome {
                    if let Some(st) = opt_st {
                        last_code = status_to_code(st);
                    }
                    break;
                }
                notified.await;
            }
        }
        Ok(ExecutionResult::new(last_code))
    }
}

// ============================================================================
// Builtin: disown [-a] [-h] [-r] [%spec...]
// ============================================================================

#[derive(Default)]
pub struct NvshDisownCommand {
    all: bool,
    nohup_only: bool,
    running_only: bool,
    specs: Vec<String>,
}

impl ParseArgs for NvshDisownCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [-h] [-ar] [jobspec ...]\n"),
            _ => format!("{name} - Remove jobs from current shell.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut cmd = Self::default();
        let mut end_opts = false;
        for arg in invocation.into_args() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                for ch in s[1..].chars() {
                    match ch {
                        'a' => cmd.all = true,
                        'h' => cmd.nohup_only = true,
                        'r' => cmd.running_only = true,
                        _ => {
                            return Err(UsageError::new(format!("disown: -{ch}: invalid option")));
                        }
                    }
                }
                continue;
            }
            cmd.specs.push(s);
        }
        Ok(cmd)
    }
}

impl Builtin<NvshExtensions> for NvshDisownCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(ref shared) = context.shell.process_launcher().jobs else {
            let _ = writeln!(context.stderr(), "{}: no job control", context.command_name);
            return Ok(ExecutionResult::general_error());
        };
        let mut stderr = context.stderr();
        let mut exit_code = 0u8;

        let target_ids: Vec<usize> = if !self.specs.is_empty() {
            let table = shared.table_lock();
            let mut ids = Vec::new();
            for spec in &self.specs {
                match table.resolve_spec(spec, false) {
                    Ok(id) => ids.push(id),
                    Err(err) => {
                        let _ = writeln!(stderr, "{}: {err}", context.command_name);
                        exit_code = 1;
                    }
                }
            }
            ids
        } else if self.all || self.running_only {
            let table = shared.table_lock();
            table
                .job_ids()
                .into_iter()
                .filter(|&id| {
                    !self.running_only
                        || table
                            .get(id)
                            .is_some_and(|j| matches!(j.status, JobStatus::Running))
                })
                .collect()
        } else {
            match shared.table_lock().resolve_optional_spec(None, false) {
                Ok(id) => vec![id],
                Err(err) => {
                    let _ = writeln!(stderr, "{}: {err}", context.command_name);
                    return Ok(ExecutionResult::new(1));
                }
            }
        };

        let mut pgids_to_disown = Vec::new();
        {
            let mut table = shared.table_lock();
            for id in target_ids {
                if let Some(job) = table.get(id) {
                    if job.pgid > 0 {
                        pgids_to_disown.push(job.pgid);
                    }
                    if self.nohup_only {
                        table.set_nohup(id, true);
                    } else {
                        for proc in &job.procs {
                            proc.kill_armed.store(false, Ordering::Release);
                        }
                        table.remove_job(id);
                    }
                }
            }
        }
        if !pgids_to_disown.is_empty()
            && let Some(ref leader) = *shared.pty_fg_lock()
        {
            for pgid in pgids_to_disown {
                let _ = leader.disown_pgid(pgid);
            }
        }
        Ok(ExecutionResult::new(exit_code))
    }
}

// ============================================================================
// Builtin: exit [n] (with Bash stopped-jobs guard & huponexit)
// ============================================================================

#[derive(Default)]
pub struct NvshExitCommand {
    code: Option<String>,
    too_many_args: bool,
}

impl ParseArgs for NvshExitCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [n]\n"),
            _ => format!("{name} - Exit the shell.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut iter = invocation.into_args().into_iter().map(String::from);
        let first = iter.next();
        let code = if first.as_deref() == Some("--") {
            iter.next()
        } else {
            first
        };
        let too_many_args = iter.next().is_some();
        Ok(Self {
            code,
            too_many_args,
        })
    }
}

impl Builtin<NvshExtensions> for NvshExitCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        if self.too_many_args {
            let _ = writeln!(context.stderr(), "{}: too many arguments", context.command_name);
            return Ok(ExecutionResult::new(1));
        }
        let exit_code = match self.code.as_deref() {
            Some(s) => match s.parse::<i32>() {
                Ok(n) => (n.rem_euclid(256)) as u8,
                Err(_) => {
                    let _ = writeln!(
                        context.stderr(),
                        "{}: {s}: numeric argument required",
                        context.command_name
                    );
                    2
                }
            },
            None => context.shell.last_exit_status(),
        };

        // Subshells inherit a copy of the parent's `SharedJobState`, so they must never warn
        // about, disown, or SIGHUP the parent shell's jobs when running `(exit N)`.
        if !context.shell.is_subshell()
            && let Some(ref shared) = context.shell.process_launcher().jobs
        {
            let has_stopped = shared.table_lock().has_stopped_jobs();
            if has_stopped && !shared.warned_stopped_exit.swap(true, Ordering::AcqRel) {
                let _ = writeln!(context.stderr(), "There are stopped jobs.");
                return Ok(ExecutionResult::new(1));
            }
            let huponexit = context.shell.options().send_sighup_to_all_jobs_on_exit;
            let mut hup_pgids = Vec::new();
            let mut keep_pgids = Vec::new();
            {
                let table = shared.table_lock();
                for id in table.job_ids() {
                    if let Some(job) = table.get(id)
                        && job.pgid > 0
                    {
                        match job.status {
                            JobStatus::Stopped(_) => hup_pgids.push(job.pgid),
                            JobStatus::Running if huponexit && !job.nohup => {
                                hup_pgids.push(job.pgid);
                            }
                            JobStatus::Running => keep_pgids.push(job.pgid),
                            JobStatus::Done { .. } => {}
                        }
                    }
                }
            }
            if !keep_pgids.is_empty()
                && let Some(ref leader) = *shared.pty_fg_lock()
            {
                for pgid in keep_pgids {
                    let _ = leader.disown_pgid(pgid);
                }
            }
            for pgid in hup_pgids {
                unsafe {
                    libc::kill(-pgid, libc::SIGHUP);
                    libc::kill(-pgid, libc::SIGCONT);
                }
            }
        }

        let mut res = ExecutionResult::new(exit_code);
        res.next_control_flow = ExecutionControlFlow::ExitShell;
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_proc(child_id: u64, pid: i32, state: ProcState) -> TrackedProc {
        TrackedProc {
            child_id,
            pid,
            pgid: pid,
            state,
            kill_armed: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn job_table_specs_and_annotations_follow_bash_rules() {
        let mut table = NvshJobTable::default();
        let j1 = table.add_job(
            101,
            101,
            "sleep 30 &".to_string(),
            1,
            JobOrigin::AsyncPipe,
            JobStatus::Running,
            vec![dummy_proc(1, 101, ProcState::Running)],
            None,
            false,
        );
        assert_eq!(j1, 1);
        assert_eq!(table.get(j1).unwrap().command, "sleep 30");
        assert_eq!(table.annotations(), (Some(1), None));

        let j2 = table.add_job(
            202,
            202,
            "cat /tmp/alpha".to_string(),
            2,
            JobOrigin::Pty,
            JobStatus::Stopped(libc::SIGTSTP),
            vec![dummy_proc(2, 202, ProcState::Stopped(libc::SIGTSTP))],
            None,
            false,
        );
        assert_eq!(j2, 2);
        // Stopped j2 is current (+), running j1 is previous (-).
        assert_eq!(table.annotations(), (Some(2), Some(1)));

        let j3 = table.add_job(
            303,
            303,
            "cat /tmp/beta &".to_string(),
            3,
            JobOrigin::AsyncPipe,
            JobStatus::Running,
            vec![dummy_proc(3, 303, ProcState::Running)],
            None,
            false,
        );
        assert_eq!(j3, 3);
        // Stopped j2 stays current (+) ahead of newly started running j3!
        assert_eq!(table.annotations(), (Some(2), Some(3)));

        // Job spec forms: %, %+, %%, %-, %N, %prefix, %?substr
        assert_eq!(table.resolve_spec("%", false), Ok(2));
        assert_eq!(table.resolve_spec("%+", false), Ok(2));
        assert_eq!(table.resolve_spec("%%", false), Ok(2));
        assert_eq!(table.resolve_spec("%-", false), Ok(3));
        assert_eq!(table.resolve_spec("%1", false), Ok(1));
        assert_eq!(table.resolve_spec("%sleep", false), Ok(1));
        assert_eq!(table.resolve_spec("%?beta", false), Ok(3));
        assert_eq!(
            table.resolve_spec("%cat", false),
            Err(JobSpecError::Ambiguous("%cat".to_string()))
        );
        assert_eq!(
            table.resolve_spec("%?alpha", false),
            Ok(2)
        );
        assert_eq!(
            table.resolve_spec("%nope", false),
            Err(JobSpecError::NoSuchJob("%nope".to_string()))
        );

        // Mark j1 Done -> formatted as Done, then cleared via take_done_notifications.
        table.mark_proc_exited(1, 0, None);
        assert_eq!(
            table.resolve_spec("%1", false),
            Err(JobSpecError::Terminated(1))
        );
        assert_eq!(table.resolve_spec("%1", true), Ok(1));
        let done = table.take_done_notifications();
        assert_eq!(done.len(), 1);
        assert!(done[0].contains("Done") && done[0].contains("sleep 30"), "done={done:?}");
        assert!(table.get(1).is_none());

        // Next added job reuses lowest free slot (1).
        let j_reused = table.add_job(
            404,
            404,
            "yes".to_string(),
            4,
            JobOrigin::Pty,
            JobStatus::Stopped(libc::SIGTSTP),
            vec![dummy_proc(4, 404, ProcState::Stopped(libc::SIGTSTP))],
            None,
            false,
        );
        assert_eq!(j_reused, 1);
        assert_eq!(table.annotations(), (Some(1), Some(2)));
        assert_eq!(
            table.format_job_line(table.get(1).unwrap(), false),
            "[1]+  Stopped                 yes"
        );
        assert_eq!(
            table.format_job_line(table.get(2).unwrap(), true),
            "[2]-   202 Stopped                 cat /tmp/alpha"
        );
    }

    #[test]
    fn option_parsers_handle_jobs_fg_bg_and_kill_specs() {
        let jobs_cmd = NvshJobsCommand::parse(Invocation::new("jobs", ["-ls", "%1"])).unwrap();
        assert!(jobs_cmd.long_pids);
        assert!(jobs_cmd.stopped_only);
        assert!(!jobs_cmd.pids_only);
        assert_eq!(jobs_cmd.specs, vec!["%1"]);

        assert!(NvshJobsCommand::parse(Invocation::new("jobs", ["-z"])).is_err());

        let fg_cmd = NvshFgCommand::parse(Invocation::new("fg", ["%2"])).unwrap();
        assert_eq!(fg_cmd.spec.as_deref(), Some("%2"));

        let bg_cmd = NvshBgCommand::parse(Invocation::new("bg", ["%1", "%3"])).unwrap();
        assert_eq!(bg_cmd.specs, vec!["%1", "%3"]);

        let k1 = NvshKillCommand::parse(Invocation::new("kill", ["%1"])).unwrap();
        assert_eq!(k1.signal, libc::SIGTERM);
        assert_eq!(k1.targets, vec!["%1"]);

        let k2 = NvshKillCommand::parse(Invocation::new("kill", ["-9", "%2"])).unwrap();
        assert_eq!(k2.signal, libc::SIGKILL);
        assert_eq!(k2.targets, vec!["%2"]);

        let k3 = NvshKillCommand::parse(Invocation::new("kill", ["-s", "HUP", "%1"])).unwrap();
        assert_eq!(k3.signal, libc::SIGHUP);
        assert_eq!(k3.targets, vec!["%1"]);

        let k4 = NvshKillCommand::parse(Invocation::new("kill", ["-TERM", "1234", "-5678"])).unwrap();
        assert_eq!(k4.signal, libc::SIGTERM);
        assert_eq!(k4.targets, vec!["1234", "-5678"]);

        let k5 = NvshKillCommand::parse(Invocation::new("kill", ["-l", "15"])).unwrap();
        assert!(k5.list_signals);
        assert_eq!(k5.list_args, vec!["15"]);
    }

    #[tokio::test]
    async fn builtins_execute_jobs_bg_fg_and_kill_job_spec() {
        use std::time::Duration;
        use tokio::sync::mpsc;

        use crate::shell::ShellEngine;
        use crate::types::{ShellEvent, ShellRequest, TermSize};

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(99, None, TermSize::default(), event_tx, &[])
            .await
            .unwrap();
        let pty_ctrl = engine.pty_control().unwrap();
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });

        let exec_and_wait = |cmd_id: u64, command: &str| {
            req_tx
                .send(ShellRequest::Execute {
                    cmd_id,
                    command: command.to_string(),
                    stdin_input: None,
                })
                .unwrap();
        };

        // 1. Start `sleep 30` and suspend via SIGTSTP.
        exec_and_wait(1, "sleep 30");
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigtstp();

        let mut cmd1_lines = Vec::new();
        let mut cmd1_bg = false;
        let cmd1_code = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                match ev {
                    ShellEvent::OutputLines { cmd_id: 1, lines, .. } => cmd1_lines.extend(lines),
                    ShellEvent::Backgrounded { cmd_id: 1, .. } => cmd1_bg = true,
                    ShellEvent::Finished { cmd_id: 1, exit_code, .. } => return exit_code,
                    _ => {}
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert!(cmd1_bg);
        assert_eq!(cmd1_code, 128 + libc::SIGTSTP);
        assert!(cmd1_lines.iter().any(|l| l.text.contains("[1]+  Stopped") && l.text.contains("sleep 30")));

        async fn run_sync(
            req_tx: &mpsc::UnboundedSender<ShellRequest>,
            rx: &mut mpsc::UnboundedReceiver<ShellEvent>,
            cmd_id: u64,
            cmd: &str,
        ) -> (Vec<String>, i32) {
            req_tx
                .send(ShellRequest::Execute {
                    cmd_id,
                    command: cmd.to_string(),
                    stdin_input: None,
                })
                .unwrap();
            let mut lines = Vec::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    ShellEvent::OutputLines {
                        cmd_id: id,
                        lines: chunk,
                        ..
                    } if id == cmd_id => {
                        lines.extend(chunk.into_iter().map(|l| l.text));
                    }
                    ShellEvent::Finished {
                        cmd_id: id,
                        exit_code,
                        ..
                    } if id == cmd_id => {
                        return (lines, exit_code);
                    }
                    _ => {}
                }
            }
            panic!("closed");
        }

        // 2. `jobs`, `jobs -l`, `jobs -p`, `jobs -s`, `jobs -r`
        let (lines, code) = run_sync(&req_tx, &mut event_rx, 2, "jobs").await;
        assert_eq!(code, 0);
        assert!(lines.iter().any(|l| l.contains("[1]+  Stopped") && l.contains("sleep 30")));

        let (lines_s, _) = run_sync(&req_tx, &mut event_rx, 3, "jobs -s").await;
        assert_eq!(lines_s.len(), 1);
        let (lines_r, _) = run_sync(&req_tx, &mut event_rx, 4, "jobs -r").await;
        assert!(lines_r.is_empty());

        let (lines_p, _) = run_sync(&req_tx, &mut event_rx, 5, "jobs -p").await;
        let pid: i32 = lines_p[0].trim().parse().unwrap();
        assert!(pid > 0);

        let (lines_l, _) = run_sync(&req_tx, &mut event_rx, 6, "jobs -l").await;
        assert!(lines_l[0].contains(&pid.to_string()));

        // 3. `bg %1` resumes it in background; `jobs -r` sees it Running.
        let (bg_lines, bg_code) = run_sync(&req_tx, &mut event_rx, 7, "bg %1").await;
        assert_eq!(bg_code, 0);
        assert!(bg_lines.iter().any(|l| l.contains("[1]+ sleep 30 &")));
        let (lines_r2, _) = run_sync(&req_tx, &mut event_rx, 8, "jobs -r").await;
        assert!(lines_r2.iter().any(|l| l.contains("[1]+  Running") && l.contains("sleep 30")));

        // 4. `fg %1` + Ctrl-C interrupts cleanly; `jobs` is empty afterward.
        exec_and_wait(9, "fg %1");
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigint();
        let fg_code = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished { cmd_id: 9, exit_code, .. } = ev {
                    return exit_code;
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert_eq!(fg_code, 128 + libc::SIGINT);
        let (lines_after, _) = run_sync(&req_tx, &mut event_rx, 10, "jobs").await;
        assert!(lines_after.is_empty(), "expected empty jobs after fg exit, got {lines_after:?}");

        // 5. `sleep 30 &` -> `kill %1` -> `jobs` reports Terminated then clears.
        let (amp_lines, amp_code) = run_sync(&req_tx, &mut event_rx, 11, "sleep 30 &").await;
        assert_eq!(amp_code, 0);
        assert!(amp_lines.iter().any(|l| l.starts_with("[1] ")));
        let (_, kill_code) = run_sync(&req_tx, &mut event_rx, 12, "kill %1").await;
        assert_eq!(kill_code, 0);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let (term_lines, _) = run_sync(&req_tx, &mut event_rx, 13, "jobs").await;
        assert!(
            term_lines.iter().any(|l| l.contains("Terminated") && l.contains("sleep 30")),
            "expected Terminated line, got {term_lines:?}"
        );
        let (empty_lines, _) = run_sync(&req_tx, &mut event_rx, 14, "jobs").await;
        assert!(empty_lines.is_empty());

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn bare_job_spec_shortcuts_execute_bg_and_fg_including_substring_spec() {
        use std::time::Duration;
        use tokio::sync::mpsc;

        use crate::shell::ShellEngine;
        use crate::types::{ShellEvent, ShellRequest, TermSize};

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(100, None, TermSize::default(), event_tx, &[])
            .await
            .unwrap();
        let pty_ctrl = engine.pty_control().unwrap();
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });

        async fn run_sync(
            req_tx: &mpsc::UnboundedSender<ShellRequest>,
            rx: &mut mpsc::UnboundedReceiver<ShellEvent>,
            cmd_id: u64,
            cmd: &str,
        ) -> (Vec<String>, i32) {
            req_tx
                .send(ShellRequest::Execute {
                    cmd_id,
                    command: cmd.to_string(),
                    stdin_input: None,
                })
                .unwrap();
            let mut lines = Vec::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    ShellEvent::OutputLines {
                        cmd_id: id,
                        lines: chunk,
                        ..
                    } if id == cmd_id => {
                        lines.extend(chunk.into_iter().map(|l| l.text));
                    }
                    ShellEvent::Finished {
                        cmd_id: id,
                        exit_code,
                        ..
                    } if id == cmd_id => {
                        return (lines, exit_code);
                    }
                    _ => {}
                }
            }
            panic!("closed");
        }

        // 1. Start `sleep 30` and suspend via SIGTSTP.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 1,
                command: "sleep 30".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigtstp();

        let cmd1_code = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished {
                    cmd_id: 1,
                    exit_code,
                    ..
                } = ev
                {
                    return exit_code;
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert_eq!(cmd1_code, 128 + libc::SIGTSTP);

        // 2. `% &` resumes the current job in background.
        let (bg_lines, bg_code) = run_sync(&req_tx, &mut event_rx, 2, "% &").await;
        assert_eq!(bg_code, 0);
        assert!(
            bg_lines.iter().any(|l| l.contains("[1]+ sleep 30 &")),
            "expected bg output from `% &`, got {bg_lines:?}"
        );
        let (lines_r, _) = run_sync(&req_tx, &mut event_rx, 3, "jobs -r").await;
        assert!(lines_r
            .iter()
            .any(|l| l.contains("[1]+  Running") && l.contains("sleep 30")));

        // 3. `%?sleep` resolves without glob expansion and suspends again via SIGTSTP.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 4,
                command: "%?sleep".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigtstp();
        let code4 = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished {
                    cmd_id: 4,
                    exit_code,
                    ..
                } = ev
                {
                    return exit_code;
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert_eq!(code4, 128 + libc::SIGTSTP);

        // 4. `%` foregrounds the current job; Ctrl-C terminates it cleanly.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 5,
                command: "%".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigint();
        let code5 = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished {
                    cmd_id: 5,
                    exit_code,
                    ..
                } = ev
                {
                    return exit_code;
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert_eq!(code5, 128 + libc::SIGINT);

        let (empty_lines, _) = run_sync(&req_tx, &mut event_rx, 6, "jobs").await;
        assert!(empty_lines.is_empty(), "expected empty jobs, got {empty_lines:?}");

        req_tx.send(ShellRequest::Shutdown).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn wait_disown_last_bg_pid_multi_bg_and_stopped_exit_guard() {
        use std::time::Duration;
        use tokio::sync::mpsc;

        use crate::shell::ShellEngine;
        use crate::types::{ShellEvent, ShellRequest, TermSize};

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let mut engine = ShellEngine::new(101, None, TermSize::default(), event_tx, &[])
            .await
            .unwrap();
        let pty_ctrl = engine.pty_control().unwrap();
        let handle = tokio::spawn(async move {
            engine.run(req_rx).await;
        });

        async fn run_sync(
            req_tx: &mpsc::UnboundedSender<ShellRequest>,
            rx: &mut mpsc::UnboundedReceiver<ShellEvent>,
            cmd_id: u64,
            cmd: &str,
        ) -> (Vec<String>, i32, bool) {
            req_tx
                .send(ShellRequest::Execute {
                    cmd_id,
                    command: cmd.to_string(),
                    stdin_input: None,
                })
                .unwrap();
            let mut lines = Vec::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    ShellEvent::OutputLines {
                        cmd_id: id,
                        lines: chunk,
                        ..
                    } if id == cmd_id => {
                        lines.extend(chunk.into_iter().map(|l| l.text));
                    }
                    ShellEvent::Finished {
                        cmd_id: id,
                        exit_code,
                        exited_shell,
                        ..
                    } if id == cmd_id => {
                        return (lines, exit_code, exited_shell);
                    }
                    _ => {}
                }
            }
            panic!("closed");
        }

        // 1. Background job sets `$!`, and `wait` blocks until done and clears jobs.
        let (lines, code, exited) = run_sync(&req_tx, &mut event_rx, 1, "sleep 0.15 & echo PID=$!").await;
        assert_eq!(code, 0);
        assert!(!exited);
        let pid_line = lines.iter().find(|l| l.starts_with("PID=")).expect("missing PID= line");
        let pid: i32 = pid_line.strip_prefix("PID=").unwrap().parse().unwrap();
        assert!(pid > 0, "expected positive $! PID, got {pid_line}");

        let (_, wait_code, _) = run_sync(&req_tx, &mut event_rx, 2, "wait").await;
        assert_eq!(wait_code, 0);
        let (jobs_after, _, _) = run_sync(&req_tx, &mut event_rx, 3, "jobs").await;
        assert!(jobs_after.is_empty(), "wait should reap done jobs: {jobs_after:?}");

        // 2. Multi-`&` launch creates two tracked jobs.
        let (m_lines, m_code, _) = run_sync(&req_tx, &mut event_rx, 4, "sleep 30 & sleep 30 &").await;
        assert_eq!(m_code, 0);
        assert!(m_lines.iter().any(|l| l.starts_with("[1] ")), "missing [1]: {m_lines:?}");
        assert!(m_lines.iter().any(|l| l.starts_with("[2] ")), "missing [2]: {m_lines:?}");

        // 3. `disown %1` removes job 1 from table while leaving job 2.
        let (_, d_code, _) = run_sync(&req_tx, &mut event_rx, 5, "disown %1").await;
        assert_eq!(d_code, 0);
        let (j_lines, _, _) = run_sync(&req_tx, &mut event_rx, 6, "jobs").await;
        assert!(!j_lines.iter().any(|l| l.starts_with("[1]")), "disowned [1] still in jobs: {j_lines:?}");
        assert!(j_lines.iter().any(|l| l.starts_with("[2]")), "expected [2] still in jobs: {j_lines:?}");

        // Clean up job 2 and disowned job 1 via OS kill using PID printed in [1] line.
        let pid1: i32 = m_lines
            .iter()
            .find(|l| l.starts_with("[1] "))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let (_, _, _) = run_sync(&req_tx, &mut event_rx, 7, "kill %2").await;
        let _ = run_sync(&req_tx, &mut event_rx, 8, "wait -n").await;
        unsafe {
            libc::kill(pid1, libc::SIGKILL);
        }

        // 4. Stopped job warns on first `exit` and exits on second consecutive `exit`.
        req_tx
            .send(ShellRequest::Execute {
                cmd_id: 9,
                command: "sleep 30".to_string(),
                stdin_input: None,
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        pty_ctrl.send_sigtstp();
        let stop_code = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = event_rx.recv().await {
                if let ShellEvent::Finished {
                    cmd_id: 9,
                    exit_code,
                    ..
                } = ev
                {
                    return exit_code;
                }
            }
            panic!("closed");
        })
        .await
        .unwrap();
        assert_eq!(stop_code, 128 + libc::SIGTSTP);

        let (warn_lines, warn_code, warn_exited) = run_sync(&req_tx, &mut event_rx, 10, "exit").await;
        assert!(!warn_exited, "first exit must be blocked by stopped job");
        assert_eq!(warn_code, 1);
        assert!(
            warn_lines.iter().any(|l| l.contains("There are stopped jobs.")),
            "expected stopped-jobs warning, got {warn_lines:?}"
        );

        let (_, exit_code, really_exited) = run_sync(&req_tx, &mut event_rx, 11, "exit 0").await;
        assert!(really_exited, "second consecutive exit must succeed");
        assert_eq!(exit_code, 0);

        handle.await.unwrap();
    }
}
