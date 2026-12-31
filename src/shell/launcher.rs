use std::future::Future;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use brush_core::ExecutionResult;
use brush_core::extensions::{DefaultProcessLauncher, DefaultTaskSpawner, ProcessLauncher, TaskSpawner};
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::processes::{ChildProcess, LaunchRequest, ProcessGroup};
use brush_core::tasks::TaskHandle;
use tokio::sync::{Notify, oneshot};

use crate::session::HistoryStore;
use crate::shell::jobs::{
    FgCommandTracker, JobOrigin, ProcState, SharedJobState, TrackedProc, NvshJobTable,
};
use crate::shell::pty_leader::{
    self, ChildStatusEvent, LeaderPgMode, LeaderSpawnRequest, PtySessionLeader,
};

tokio::task_local! {
    pub(crate) static CURRENT_BG_CTX: Option<BgJobContext>;
}

/// Explicit background-job ownership propagated through `NvshTaskSpawner` so delayed
/// children (`{ read -t 0.3; sleep 1; } &`) attach to their own job and redirected
/// foreground commands (`sleep 1 </dev/null >/dev/null 2>&1`) are never misclassified.
#[derive(Clone)]
pub(crate) struct BgJobContext {
    pub(crate) job_id: usize,
    pub(crate) active_tasks: Arc<AtomicUsize>,
    pub(crate) first_spawn: Arc<Notify>,
    pub(crate) jobs: Arc<SharedJobState>,
}

struct BgTaskGuard(BgJobContext);

impl Drop for BgTaskGuard {
    fn drop(&mut self) {
        if self.0.active_tasks.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.first_spawn.notify_waiters();
            let mut table = self.0.jobs.table_lock();
            if table
                .get(self.0.job_id)
                .is_some_and(|j| j.origin == JobOrigin::AsyncPipe && j.procs.is_empty())
            {
                table.remove_job(self.0.job_id);
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct NvshTaskSpawner;

impl TaskSpawner for NvshTaskSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if let Ok(Some(ctx)) = CURRENT_BG_CTX.try_with(Clone::clone) {
            ctx.active_tasks.fetch_add(1, Ordering::AcqRel);
            let guard = BgTaskGuard(ctx.clone());
            DefaultTaskSpawner.spawn(CURRENT_BG_CTX.scope(Some(ctx), async move {
                let _guard = guard;
                future.await
            }))
        } else {
            DefaultTaskSpawner.spawn(future)
        }
    }

    // `TaskSpawner::spawn_blocking` returns a future yielding `TaskHandle`, which itself implements `Future`.
    #[allow(clippy::async_yields_async)]
    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        let bg_ctx = CURRENT_BG_CTX.try_with(Clone::clone).ok().flatten();
        async move {
            if let Some(ctx) = bg_ctx {
                ctx.active_tasks.fetch_add(1, Ordering::AcqRel);
                let guard = BgTaskGuard(ctx.clone());
                DefaultTaskSpawner
                    .spawn_blocking(CURRENT_BG_CTX.scope(Some(ctx), async move {
                        let _guard = guard;
                        future.await
                    }))
                    .await
            } else {
                DefaultTaskSpawner.spawn_blocking(future).await
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct NvshProcessLauncher {
    pub(crate) active_pgid: Arc<AtomicI32>,
    pub(crate) leader: Option<Arc<Mutex<Option<PtySessionLeader>>>>,
    pub(crate) jobs: Option<Arc<SharedJobState>>,
    pub(crate) history: Option<HistoryStore>,
}

fn open_file_to_owned_fd(file: &OpenFile) -> io::Result<OwnedFd> {
    match file {
        OpenFile::Stdin(s) => s.as_fd().try_clone_to_owned(),
        OpenFile::Stdout(s) => s.as_fd().try_clone_to_owned(),
        OpenFile::Stderr(s) => s.as_fd().try_clone_to_owned(),
        OpenFile::File(f) => f.as_fd().try_clone_to_owned(),
        OpenFile::PipeReader(r) => r.as_fd().try_clone_to_owned(),
        OpenFile::PipeWriter(w) => w.as_fd().try_clone_to_owned(),
        OpenFile::Stream(s) => s.try_clone_to_owned().map_err(io::Error::other),
        _ => Err(io::Error::other("unsupported OpenFile variant")),
    }
}

struct KillPgidOnDrop {
    pgid: i32,
    armed: Arc<AtomicBool>,
}

impl Drop for KillPgidOnDrop {
    fn drop(&mut self) {
        if self.armed.load(Ordering::Acquire) && self.pgid > 0 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ChildUpdate {
    Stopped(i32),
    Exited { code: i32, signal: Option<i32> },
}

fn apply_child_update_in_table(table: &mut NvshJobTable, child_id: u64, update: ChildUpdate) -> bool {
    match update {
        ChildUpdate::Stopped(sig) => table.mark_proc_stopped(child_id, sig).is_some(),
        ChildUpdate::Exited { code, signal } => table.mark_proc_exited(child_id, code, signal).is_some(),
    }
}

fn update_child_state(
    shared: &Arc<SharedJobState>,
    tracker_opt: &Option<Arc<Mutex<FgCommandTracker>>>,
    child_id: u64,
    update: ChildUpdate,
) {
    {
        let mut table = shared.table_lock();
        if apply_child_update_in_table(&mut table, child_id, update) {
            shared.notify.notify_waiters();
            return;
        }
    }
    if let Some(tracker_arc) = tracker_opt {
        let mut retry_table = false;
        {
            let mut tracker = tracker_arc.lock().unwrap_or_else(PoisonError::into_inner);
            if tracker.parked {
                retry_table = true;
            } else {
                let new_state = match update {
                    ChildUpdate::Stopped(sig) => ProcState::Stopped(sig),
                    ChildUpdate::Exited { code, signal } => ProcState::Exited { code, signal },
                };
                for proc in &mut tracker.procs {
                    if proc.child_id == child_id {
                        proc.state = new_state;
                    }
                }
                if let ChildUpdate::Stopped(sig) = update {
                    let all_live_stopped = tracker
                        .procs
                        .iter()
                        .all(|p| !matches!(p.state, ProcState::Running))
                        && tracker
                            .procs
                            .iter()
                            .any(|p| matches!(p.state, ProcState::Stopped(_)));
                    if all_live_stopped && let Some(tx) = tracker.stopped_tx.take() {
                        let _ = tx.send(sig);
                    }
                }
            }
        }
        if retry_table {
            let mut table = shared.table_lock();
            if apply_child_update_in_table(&mut table, child_id, update) {
                shared.notify.notify_waiters();
            }
        }
    }
}

impl ProcessLauncher for NvshProcessLauncher {
    fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
        let Some(ref leader_arc) = self.leader else {
            return DefaultProcessLauncher.spawn(request);
        };

        let stdin_is_tty = request
            .open_files
            .try_fd(OpenFiles::STDIN_FD)
            .is_some_and(OpenFile::is_terminal);
        let stdout_is_tty = request
            .open_files
            .try_fd(OpenFiles::STDOUT_FD)
            .is_some_and(OpenFile::is_terminal);
        let stderr_is_tty = request
            .open_files
            .try_fd(OpenFiles::STDERR_FD)
            .is_some_and(OpenFile::is_terminal);
        let is_bg_job = CURRENT_BG_CTX
            .try_with(|ctx| ctx.is_some())
            .unwrap_or(false);
        let is_fg_cmd = !is_bg_job
            && self.jobs.as_ref().is_some_and(|shared| {
                shared
                    .fg_tracker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some()
            });
        let take_foreground =
            !is_bg_job && (stdin_is_tty || stdout_is_tty || stderr_is_tty || is_fg_cmd);

        let pg_mode = match request.process_group {
            ProcessGroup::New { .. } => LeaderPgMode::New { take_foreground },
            ProcessGroup::Join(pgid) => LeaderPgMode::Join {
                pgid,
                take_foreground,
            },
            ProcessGroup::Inherit => LeaderPgMode::Inherit { take_foreground },
            ProcessGroup::NewSession => LeaderPgMode::New { take_foreground },
            _ => LeaderPgMode::New { take_foreground },
        };

        let mut owned_fds: Vec<(libc::c_int, OwnedFd)> = Vec::new();
        for (child_fd, file) in request.open_files.iter_fds() {
            let owned = open_file_to_owned_fd(file)?;
            owned_fds.push((child_fd, owned));
        }
        let raw_fds: Vec<(libc::c_int, libc::c_int)> = owned_fds
            .iter()
            .map(|(child_fd, owned)| (*child_fd, owned.as_raw_fd()))
            .collect();

        let leader_req = LeaderSpawnRequest {
            program: request.program.as_os_str().as_bytes(),
            argv0: request.argv0.as_bytes(),
            args: &request.args,
            env: &request.env,
            cwd: request.working_dir.as_os_str().as_bytes(),
            pg_mode,
            fds: &raw_fds,
        };

        let spawned = leader_arc
            .lock()
            .map_err(|_| io::Error::other("PTY session leader mutex poisoned"))?
            .as_ref()
            .ok_or_else(|| io::Error::other("PTY session leader already shut down"))?
            .spawn_child(&leader_req)?;
        drop(owned_fds);

        let pid = spawned.pid;
        let pgid = spawned.pgid;
        let done_rx = spawned.done_rx;

        if pgid > 0 && (take_foreground || self.active_pgid.load(Ordering::Relaxed) <= 0) {
            self.active_pgid.store(pgid, Ordering::Relaxed);
        }

        let kill_armed = Arc::new(AtomicBool::new(request.kill_on_drop));

        let Some(ref shared) = self.jobs else {
            let armed_clone = Arc::clone(&kill_armed);
            let exited = async move {
                let guard = KillPgidOnDrop {
                    pgid,
                    armed: armed_clone,
                };
                let status = tokio::task::spawn_blocking(move || pty_leader::wait_done_status(done_rx))
                    .await
                    .map_err(io::Error::other)??;
                guard.armed.store(false, Ordering::Release);
                Ok(ExecutionResult::from(std::process::Output {
                    status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                }))
            };
            return Ok(ChildProcess::from_future(exited));
        };

        let child_id = shared.alloc_child_id();
        let proc_entry = TrackedProc {
            child_id,
            pid,
            pgid,
            state: ProcState::Running,
            kill_armed: Arc::clone(&kill_armed),
        };

        let tracker_for_monitor: Option<Arc<Mutex<FgCommandTracker>>> = {
            if let Ok(Some(bg_ctx)) = CURRENT_BG_CTX.try_with(Clone::clone) {
                let mut table = shared.table_lock();
                let was_unassigned = table
                    .get(bg_ctx.job_id)
                    .is_some_and(|j| j.lead_pid <= 0);
                table.attach_proc(bg_ctx.job_id, proc_entry);
                drop(table);
                if was_unassigned && pid > 0 {
                    shared.last_bg_pid.store(pid, Ordering::Release);
                }
                bg_ctx.first_spawn.notify_waiters();
                None
            } else {
                let fg_opt = shared
                    .fg_tracker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if let Some(tracker) = fg_opt {
                    tracker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .procs
                        .push(proc_entry);
                    Some(tracker)
                } else {
                    None
                }
            }
        };

        let (exit_tx, exit_rx) = oneshot::channel::<io::Result<ExitStatus>>();
        let shared_monitor = Arc::clone(shared);
        let armed_monitor = Arc::clone(&kill_armed);

        // Dedicated ChildMonitor keeps reading `done_rx` across Stopped -> bg/fg -> Exited.
        tokio::task::spawn_blocking(move || {
            loop {
                match pty_leader::read_status_event(done_rx.as_raw_fd()) {
                    Ok(Some(ChildStatusEvent::Stopped(sig))) => {
                        update_child_state(
                            &shared_monitor,
                            &tracker_for_monitor,
                            child_id,
                            ChildUpdate::Stopped(sig),
                        );
                    }
                    Ok(Some(ChildStatusEvent::Exited(status))) => {
                        armed_monitor.store(false, Ordering::Release);
                        let code = status
                            .code()
                            .unwrap_or_else(|| status.signal().map_or(1, |s| 128 + s));
                        update_child_state(
                            &shared_monitor,
                            &tracker_for_monitor,
                            child_id,
                            ChildUpdate::Exited {
                                code,
                                signal: status.signal(),
                            },
                        );
                        let _ = exit_tx.send(Ok(status));
                        break;
                    }
                    Ok(None) => {
                        armed_monitor.store(false, Ordering::Release);
                        update_child_state(
                            &shared_monitor,
                            &tracker_for_monitor,
                            child_id,
                            ChildUpdate::Exited {
                                code: 1,
                                signal: None,
                            },
                        );
                        let _ = exit_tx.send(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF reading from PTY session leader",
                        )));
                        break;
                    }
                    Err(err) => {
                        armed_monitor.store(false, Ordering::Release);
                        update_child_state(
                            &shared_monitor,
                            &tracker_for_monitor,
                            child_id,
                            ChildUpdate::Exited {
                                code: 1,
                                signal: None,
                            },
                        );
                        let _ = exit_tx.send(Err(err));
                        break;
                    }
                }
            }
            drop(done_rx);
        });

        let exited = async move {
            let guard = KillPgidOnDrop {
                pgid,
                armed: kill_armed,
            };
            let status = exit_rx
                .await
                .map_err(|_| io::Error::other("child monitor exited unexpectedly"))??;
            guard.armed.store(false, Ordering::Release);
            Ok(ExecutionResult::from(std::process::Output {
                status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }))
        };
        Ok(ChildProcess::from_future(exited))
    }

    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        DefaultProcessLauncher.exec(request)
    }
}
