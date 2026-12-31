//! Persistent per-session Unix PTY session leader.
//!
//! Because `nvsh` hosts multiple `brush-core` shell sessions inside one process, external
//! commands cannot inherit `nvsh`'s outer terminal as `/dev/tty` (doing so triggers
//! `SIGTTIN`/`SIGTTOU`, stopping `/dev/tty` apps like `fzf`, `vim`, `less`, and `ssh`).
//! Conversely, making each individual child call `setsid() + TIOCSCTTY` causes macOS to
//! call `vnode_revoke()` on the PTY slave the instant that child exits, breaking pipelines
//! (`cmd1 | cmd2`) and compound commands (`sleep 0.05; printf ...`).
//!
//! `PtySessionLeader` solves both cleanly in the standard Unix way: each `PtySession` forks
//! one tiny long-lived session leader that calls `setsid() + TIOCSCTTY` ONCE on the PTY
//! slave and stays alive for the lifetime of the session. `NvshProcessLauncher` sends spawn
//! requests (plus file descriptors via `SCM_RIGHTS`) over a private Unix socketpair; the
//! leader forks/execs every external child inside that session and reaps them via `SIGCHLD`.
//!
//! Everything executed after `fork()` in the leader uses only POSIX async-signal-safe `libc`
//! syscalls and pre-allocated buffers (zero heap allocation, zero Rust std locks).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicI32, Ordering};

const REQ_BUF_CAP: usize = 256 * 1024;
const MAX_FDS: usize = 64;
const MAX_ACTIVE_CHILDREN: usize = 128;
const MAX_ARGS_OR_ENV: usize = 4096;
const REQ_SPAWN: u8 = 1;
const REQ_SET_FG: u8 = 2;
const REQ_DISOWN_PGID: u8 = 3;

/// Process group mode requested for a child spawned under the PTY session leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderPgMode {
    /// Start a new process group (`pgid = child_pid`).
    New { take_foreground: bool },
    /// Join an existing process group (`pgid`) in the leader's session.
    Join { pgid: i32, take_foreground: bool },
    /// Inherit the leader's session (new foreground group if `take_foreground`).
    Inherit { take_foreground: bool },
}

/// Serialized spawn request sent to the persistent PTY session leader.
pub struct LeaderSpawnRequest<'a> {
    pub program: &'a [u8],
    pub argv0: &'a [u8],
    pub args: &'a [String],
    pub env: &'a [(String, String)],
    pub cwd: &'a [u8],
    pub pg_mode: LeaderPgMode,
    /// `(target_child_fd, parent_fd)` pairs transferred via `SCM_RIGHTS`.
    pub fds: &'a [(libc::c_int, libc::c_int)],
}

/// Handle returned immediately after the leader forks and execs a child process.
pub struct SpawnedChild {
    pub pid: i32,
    pub pgid: i32,
    pub done_rx: OwnedFd,
}

/// Lifecycle status event emitted on a spawned child's `done_rx` pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildStatusEvent {
    Stopped(i32),
    Exited(ExitStatus),
}

/// Parent-side handle owning the persistent PTY session leader process.
pub struct PtySessionLeader {
    sock: OwnedFd,
    leader_pid: libc::pid_t,
}

impl PtySessionLeader {
    /// Fork a new persistent session leader whose controlling terminal is `slave_fd`.
    pub fn spawn(slave_fd: libc::c_int) -> io::Result<Self> {
        Self::spawn_with_max_children(slave_fd, MAX_ACTIVE_CHILDREN)
    }

    fn spawn_with_max_children(slave_fd: libc::c_int, max_children: usize) -> io::Result<Self> {
        let mut socks = [-1 as libc::c_int; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, socks.as_mut_ptr()) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let parent_sock = unsafe { OwnedFd::from_raw_fd(socks[0]) };
        let child_sock = unsafe { OwnedFd::from_raw_fd(socks[1]) };
        set_cloexec(parent_sock.as_raw_fd())?;
        set_cloexec(child_sock.as_raw_fd())?;

        // Duplicate slave_fd for the leader (marked FD_CLOEXEC so grandchildren never inherit it).
        let leader_slave_raw = unsafe { libc::fcntl(slave_fd, libc::F_DUPFD_CLOEXEC, 3) };
        if leader_slave_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let leader_slave = unsafe { OwnedFd::from_raw_fd(leader_slave_raw) };

        // Self-pipe for SIGCHLD wakeup inside the leader (pre-created before fork).
        let mut sig_pipe = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe(sig_pipe.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let sig_rx = unsafe { OwnedFd::from_raw_fd(sig_pipe[0]) };
        let sig_tx = unsafe { OwnedFd::from_raw_fd(sig_pipe[1]) };
        set_cloexec(sig_rx.as_raw_fd())?;
        set_cloexec(sig_tx.as_raw_fd())?;
        set_nonblocking(sig_rx.as_raw_fd())?;
        set_nonblocking(sig_tx.as_raw_fd())?;

        // Pre-allocate the leader's receive buffer & pointer tables in the parent so the
        // forked child never invokes the heap allocator.
        let mut req_buf = vec![0u8; REQ_BUF_CAP];
        let mut argv_ptrs = vec![std::ptr::null::<libc::c_char>(); MAX_ARGS_OR_ENV + 1];
        let mut envp_ptrs = vec![std::ptr::null::<libc::c_char>(); MAX_ARGS_OR_ENV + 1];

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Child: persistent PTY session leader. Never returns.
            let csock = child_sock.as_raw_fd();
            let cslave = leader_slave.as_raw_fd();
            let srx = sig_rx.as_raw_fd();
            let stx = sig_tx.as_raw_fd();
            // Close parent's socket end without running Rust Drop glue that might lock.
            unsafe {
                libc::close(parent_sock.as_raw_fd());
                session_leader_main(
                    csock,
                    cslave,
                    srx,
                    stx,
                    req_buf.as_mut_ptr(),
                    req_buf.len(),
                    argv_ptrs.as_mut_ptr(),
                    envp_ptrs.as_mut_ptr(),
                    max_children,
                );
            }
        }

        // Parent: drop child-only fds and wait for the 1-byte ready ack confirming setsid+TIOCSCTTY.
        drop(child_sock);
        drop(leader_slave);
        drop(sig_rx);
        drop(sig_tx);

        let mut ready = [0u8; 1];
        read_exact_fd(parent_sock.as_raw_fd(), &mut ready)?;
        if ready[0] != 1 {
            let mut status: libc::c_int = 0;
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            return Err(io::Error::other("PTY session leader failed to initialize"));
        }

        Ok(Self {
            sock: parent_sock,
            leader_pid: pid,
        })
    }

    /// Ask the session leader to fork/exec `req` inside the PTY's session.
    pub fn spawn_child(&self, req: &LeaderSpawnRequest<'_>) -> io::Result<SpawnedChild> {
        // Create a pipe whose write end is transferred to the leader; the leader writes
        // the raw 4-byte waitpid status to it once the child exits.
        let mut done_pipe = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe(done_pipe.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let done_rx = unsafe { OwnedFd::from_raw_fd(done_pipe[0]) };
        let done_tx = unsafe { OwnedFd::from_raw_fd(done_pipe[1]) };
        set_cloexec(done_rx.as_raw_fd())?;
        set_cloexec(done_tx.as_raw_fd())?;

        // Build fd list: [done_tx, ...req.fds]
        if req.fds.len() + 1 > MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many file descriptors for PTY child",
            ));
        }
        let mut send_fds = Vec::with_capacity(req.fds.len() + 1);
        send_fds.push(done_tx.as_raw_fd());
        for &(_, pfd) in req.fds {
            send_fds.push(pfd);
        }

        // Encode flat request payload:
        //   [total_len: u32][opcode: u8 = REQ_SPAWN][pg_kind: u8][take_fg: u8][reserved: u8]
        //   [join_pgid: i32][n_child_fds: u32][target_fds: i32 * n_child_fds]
        //   [argc: u32][envc: u32]
        //   [program\0][cwd\0][argv0\0][arg1\0...][env0\0...]
        let mut buf = Vec::with_capacity(2048);
        buf.extend_from_slice(&0u32.to_ne_bytes()); // placeholder for total_len
        let (pg_kind, take_fg, join_pgid): (u8, u8, i32) = match req.pg_mode {
            LeaderPgMode::New { take_foreground } => (0, u8::from(take_foreground), 0),
            LeaderPgMode::Join {
                pgid,
                take_foreground,
            } => (1, u8::from(take_foreground), pgid),
            LeaderPgMode::Inherit { take_foreground } => (2, u8::from(take_foreground), 0),
        };
        buf.push(REQ_SPAWN);
        buf.push(pg_kind);
        buf.push(take_fg);
        buf.push(0);
        buf.extend_from_slice(&join_pgid.to_ne_bytes());
        buf.extend_from_slice(&(req.fds.len() as u32).to_ne_bytes());
        for &(target_fd, _) in req.fds {
            buf.extend_from_slice(&target_fd.to_ne_bytes());
        }
        let argc = 1 + req.args.len();
        if argc > MAX_ARGS_OR_ENV || req.env.len() > MAX_ARGS_OR_ENV {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many args or env entries",
            ));
        }
        buf.extend_from_slice(&(argc as u32).to_ne_bytes());
        buf.extend_from_slice(&(req.env.len() as u32).to_ne_bytes());

        push_cstr(&mut buf, req.program);
        push_cstr(&mut buf, req.cwd);
        push_cstr(&mut buf, req.argv0);
        for arg in req.args {
            push_cstr(&mut buf, arg.as_bytes());
        }
        for (k, v) in req.env {
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }

        if buf.len() > REQ_BUF_CAP {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "spawn request exceeds PTY leader buffer capacity",
            ));
        }
        let total_len = buf.len() as u32;
        buf[0..4].copy_from_slice(&total_len.to_ne_bytes());

        // Send first chunk alongside SCM_RIGHTS fds, then any remaining payload bytes.
        send_with_fds(self.sock.as_raw_fd(), &buf, &send_fds)?;
        drop(done_tx);

        // Read 12-byte response: [errno: i32, pid: i32, pgid: i32]
        let mut resp = [0u8; 12];
        read_exact_fd(self.sock.as_raw_fd(), &mut resp)?;
        let err_no = i32::from_ne_bytes(resp[0..4].try_into().unwrap());
        let child_pid = i32::from_ne_bytes(resp[4..8].try_into().unwrap());
        let child_pgid = i32::from_ne_bytes(resp[8..12].try_into().unwrap());

        if err_no != 0 {
            return Err(io::Error::from_raw_os_error(err_no));
        }

        Ok(SpawnedChild {
            pid: child_pid,
            pgid: child_pgid,
            done_rx,
        })
    }

    /// Move a live process group (or `leader_pgid`) into the PTY foreground via `tcsetpgrp`.
    pub fn set_foreground(&self, pgid: libc::pid_t) -> io::Result<()> {
        self.send_pgid_control(REQ_SET_FG, pgid, "REQ_SET_FG")
    }

    /// Detach a process group from teardown SIGHUP/SIGCONT (used by `disown` / `exit`).
    pub fn disown_pgid(&self, pgid: libc::pid_t) -> io::Result<()> {
        self.send_pgid_control(REQ_DISOWN_PGID, pgid, "REQ_DISOWN_PGID")
    }

    fn send_pgid_control(&self, opcode: u8, pgid: libc::pid_t, label: &str) -> io::Result<()> {
        let mut buf = [0u8; 12];
        buf[0..4].copy_from_slice(&12u32.to_ne_bytes());
        buf[4] = opcode;
        buf[8..12].copy_from_slice(&pgid.to_ne_bytes());

        let mut off = 0;
        while off < buf.len() {
            let n = unsafe {
                libc::write(
                    self.sock.as_raw_fd(),
                    buf[off..].as_ptr().cast(),
                    buf.len() - off,
                )
            };
            if n > 0 {
                off += n as usize;
            } else if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!("short write sending {label} to PTY session leader"),
                ));
            }
        }

        let mut resp = [0u8; 4];
        read_exact_fd(self.sock.as_raw_fd(), &mut resp)?;
        let err_no = i32::from_ne_bytes(resp);
        if err_no != 0 {
            return Err(io::Error::from_raw_os_error(err_no));
        }
        Ok(())
    }
}

impl Drop for PtySessionLeader {
    fn drop(&mut self) {
        // Closing the socket tells the leader to exit cleanly; reap it without hanging.
        unsafe {
            libc::shutdown(self.sock.as_raw_fd(), libc::SHUT_RDWR);
        }
        let mut status: libc::c_int = 0;
        for _ in 0..50 {
            let rc = unsafe { libc::waitpid(self.leader_pid, &mut status, libc::WNOHANG) };
            if rc == self.leader_pid || rc < 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        unsafe {
            libc::kill(-self.leader_pid, libc::SIGHUP);
            libc::kill(self.leader_pid, libc::SIGKILL);
            libc::waitpid(self.leader_pid, &mut status, 0);
        }
    }
}

/// Read the next `Stopped` or `Exited` status event from `done_rx_fd` (`Ok(None)` on clean EOF).
pub fn read_status_event(done_rx_fd: libc::c_int) -> io::Result<Option<ChildStatusEvent>> {
    let mut raw = [0u8; 4];
    let mut off = 0;
    while off < 4 {
        let n = unsafe { libc::read(done_rx_fd, raw[off..].as_mut_ptr().cast(), 4 - off) };
        if n > 0 {
            off += n as usize;
        } else if n == 0 {
            if off == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading child status from PTY session leader",
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    let wstatus = i32::from_ne_bytes(raw);
    if libc::WIFSTOPPED(wstatus) {
        Ok(Some(ChildStatusEvent::Stopped(libc::WSTOPSIG(wstatus))))
    } else {
        Ok(Some(ChildStatusEvent::Exited(ExitStatus::from_raw(wstatus))))
    }
}

/// Block on `done_rx` until the session leader reports the child has exited.
pub fn wait_done_status(done_rx: OwnedFd) -> io::Result<ExitStatus> {
    loop {
        match read_status_event(done_rx.as_raw_fd())? {
            Some(ChildStatusEvent::Stopped(_)) => continue,
            Some(ChildStatusEvent::Exited(status)) => return Ok(status),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading from PTY session leader",
                ));
            }
        }
    }
}

fn push_cstr(buf: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        if b != 0 {
            buf.push(b);
        }
    }
    buf.push(0);
}

fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_exact_fd(fd: libc::c_int, buf: &mut [u8]) -> io::Result<()> {
    let mut off = 0;
    while off < buf.len() {
        let n = unsafe { libc::read(fd, buf[off..].as_mut_ptr().cast(), buf.len() - off) };
        if n > 0 {
            off += n as usize;
        } else if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF reading from PTY session leader",
            ));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

fn send_with_fds(sock: libc::c_int, data: &[u8], fds: &[libc::c_int]) -> io::Result<()> {
    let fd_bytes = std::mem::size_of_val(fds);
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes as libc::c_uint) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let first_chunk = data.len().min(4096);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: first_chunk,
    };

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as libc::c_uint) as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            fd_bytes,
        );
    }

    let sent = loop {
        let n = unsafe { libc::sendmsg(sock, &msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break n as usize;
    };

    // Send remaining payload bytes (if any).
    let mut off = sent;
    while off < data.len() {
        let n = unsafe { libc::write(sock, data[off..].as_ptr().cast(), data.len() - off) };
        if n > 0 {
            off += n as usize;
        } else if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short write to PTY session leader",
            ));
        }
    }
    Ok(())
}

// ============================================================================
// Forked Session Leader (strictly async-signal-safe libc only; zero allocations)
// ============================================================================

static LEADER_SIGCHLD_TX: AtomicI32 = AtomicI32::new(-1);

extern "C" fn leader_sigchld_handler(_sig: libc::c_int) {
    let fd = LEADER_SIGCHLD_TX.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        unsafe {
            let _ = libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveChild {
    pid: libc::pid_t,
    pgid: libc::pid_t,
    done_fd: libc::c_int,
    took_fg: bool,
    stopped: bool,
    disowned: bool,
}

unsafe fn restore_fg_pgid(
    children: &[ActiveChild],
    slave_fd: libc::c_int,
    leader_pgid: libc::pid_t,
    current_fg_pgid: &mut libc::pid_t,
) {
    let mut target = leader_pgid;
    let mut i = children.len();
    while i > 0 {
        i -= 1;
        if !children[i].stopped && children[i].took_fg && children[i].pgid > 0 {
            target = children[i].pgid;
            break;
        }
    }
    unsafe {
        let _ = libc::tcsetpgrp(slave_fd, target);
    }
    *current_fg_pgid = target;
}

unsafe fn close_inherited_fds_except(keep: &[libc::c_int]) {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let max_fd = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0
        && rl.rlim_cur > 0
    {
        (rl.rlim_cur.min(4096)) as libc::c_int
    } else {
        1024
    };
    for fd in 3..max_fd {
        let mut should_keep = false;
        for &k in keep {
            if fd == k {
                should_keep = true;
                break;
            }
        }
        if !should_keep {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn session_leader_main(
    sock: libc::c_int,
    slave_fd: libc::c_int,
    sig_rx: libc::c_int,
    sig_tx: libc::c_int,
    req_buf: *mut u8,
    req_cap: usize,
    argv_ptrs: *mut *const libc::c_char,
    envp_ptrs: *mut *const libc::c_char,
    max_children: usize,
) -> ! {
    unsafe {
        close_inherited_fds_except(&[sock, slave_fd, sig_rx, sig_tx]);

        if libc::setsid() == -1 {
            let fail: u8 = 0;
            let _ = libc::write(sock, (&fail as *const u8).cast(), 1);
            libc::_exit(1);
        }

        #[cfg(target_os = "macos")]
        let tiocsctty: libc::c_ulong = libc::TIOCSCTTY.into();
        #[cfg(not(target_os = "macos"))]
        let tiocsctty = libc::TIOCSCTTY;

        if libc::ioctl(slave_fd, tiocsctty, 0) == -1 {
            let fail: u8 = 0;
            let _ = libc::write(sock, (&fail as *const u8).cast(), 1);
            libc::_exit(1);
        }

        // Ignore job-control & terminal signals in the session leader itself (including SIGHUP
        // so closing the PTY master never kills the leader before its teardown loop signals
        // background/pipeline process groups).
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        libc::signal(libc::SIGTSTP, libc::SIG_IGN);
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);

        // Install SIGCHLD self-pipe wakeup handler (including child stop notifications).
        LEADER_SIGCHLD_TX.store(sig_tx, Ordering::Relaxed);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = leader_sigchld_handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());

        let leader_pgid = libc::getpgrp();
        let _ = libc::tcsetpgrp(slave_fd, leader_pgid);
        let mut current_fg_pgid = leader_pgid;

        // Notify parent we are ready.
        let ok: u8 = 1;
        if libc::write(sock, (&ok as *const u8).cast(), 1) != 1 {
            libc::_exit(1);
        }

        let max_children = max_children.clamp(1, MAX_ACTIVE_CHILDREN);
        let mut children_buf = [ActiveChild {
            pid: 0,
            pgid: 0,
            done_fd: -1,
            took_fg: false,
            stopped: false,
            disowned: false,
        }; MAX_ACTIVE_CHILDREN];
        let children = &mut children_buf[..max_children];
        let mut n_children: usize = 0;

        let mut pfds = [
            libc::pollfd {
                fd: sock,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_rx,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        loop {
            pfds[0].revents = 0;
            pfds[1].revents = 0;
            let prc = libc::poll(pfds.as_mut_ptr(), 2, 100);
            if prc < 0 {
                if get_errno() == libc::EINTR {
                    reap_children(
                        children,
                        &mut n_children,
                        slave_fd,
                        leader_pgid,
                        &mut current_fg_pgid,
                    );
                    continue;
                }
                break;
            }

            if (pfds[1].revents & libc::POLLIN) != 0 {
                let mut drain = [0u8; 64];
                while libc::read(sig_rx, drain.as_mut_ptr().cast(), drain.len()) > 0 {}
                reap_children(
                    children,
                    &mut n_children,
                    slave_fd,
                    leader_pgid,
                    &mut current_fg_pgid,
                );
            }

            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                let keep_going = handle_spawn_request(
                    sock,
                    slave_fd,
                    leader_pgid,
                    &mut current_fg_pgid,
                    req_buf,
                    req_cap,
                    argv_ptrs,
                    envp_ptrs,
                    children,
                    &mut n_children,
                );
                if !keep_going {
                    break;
                }
            }

            reap_children(
                children,
                &mut n_children,
                slave_fd,
                leader_pgid,
                &mut current_fg_pgid,
            );
        }

        // Parent closed socket: hang up (and continue, in case stopped) any lingering children
        // by process group and exit cleanly.
        for child in &children[..n_children] {
            if !child.disowned {
                if child.pgid > 0 && child.pgid != leader_pgid {
                    libc::kill(-child.pgid, libc::SIGHUP);
                    libc::kill(-child.pgid, libc::SIGCONT);
                } else if child.pid > 0 {
                    libc::kill(child.pid, libc::SIGHUP);
                    libc::kill(child.pid, libc::SIGCONT);
                }
            }
            if child.done_fd >= 0 {
                libc::close(child.done_fd);
            }
        }
        libc::_exit(0);
    }
}

unsafe fn reap_children(
    children: &mut [ActiveChild],
    n_children: &mut usize,
    slave_fd: libc::c_int,
    leader_pgid: libc::pid_t,
    current_fg_pgid: &mut libc::pid_t,
) {
    unsafe {
        loop {
            let mut wstatus: libc::c_int = 0;
            let pid = libc::waitpid(-1, &mut wstatus, libc::WNOHANG | libc::WUNTRACED);
            if pid <= 0 {
                break;
            }
            if libc::WIFSTOPPED(wstatus) {
                let mut done_fd: libc::c_int = -1;
                let mut stopped_pgid: libc::pid_t = 0;
                let mut i = 0;
                while i < *n_children {
                    if children[i].pid == pid {
                        children[i].stopped = true;
                        done_fd = children[i].done_fd;
                        stopped_pgid = children[i].pgid;
                        break;
                    }
                    i += 1;
                }
                if stopped_pgid > 0 && stopped_pgid == *current_fg_pgid {
                    let mut pgid_still_running = false;
                    for c in &children[..*n_children] {
                        if c.pgid == stopped_pgid && !c.stopped {
                            pgid_still_running = true;
                            break;
                        }
                    }
                    if !pgid_still_running {
                        let _ = libc::tcsetpgrp(slave_fd, leader_pgid);
                        *current_fg_pgid = leader_pgid;
                    }
                }
                if done_fd >= 0 {
                    let bytes = wstatus.to_ne_bytes();
                    let _ = libc::write(done_fd, bytes.as_ptr().cast(), 4);
                }
            } else {
                let mut done_fd: libc::c_int = -1;
                let mut reaped_pgid: libc::pid_t = 0;
                let mut i = 0;
                while i < *n_children {
                    if children[i].pid == pid {
                        done_fd = children[i].done_fd;
                        reaped_pgid = children[i].pgid;
                        *n_children -= 1;
                        children[i] = children[*n_children];
                        break;
                    }
                    i += 1;
                }
                if reaped_pgid > 0 && reaped_pgid == *current_fg_pgid {
                    let mut pgid_still_running = false;
                    for c in &children[..*n_children] {
                        if c.pgid == reaped_pgid && !c.stopped {
                            pgid_still_running = true;
                            break;
                        }
                    }
                    if !pgid_still_running {
                        restore_fg_pgid(
                            &children[..*n_children],
                            slave_fd,
                            leader_pgid,
                            current_fg_pgid,
                        );
                    }
                }
                if done_fd >= 0 {
                    let bytes = wstatus.to_ne_bytes();
                    let _ = libc::write(done_fd, bytes.as_ptr().cast(), 4);
                    libc::close(done_fd);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn handle_spawn_request(
    sock: libc::c_int,
    slave_fd: libc::c_int,
    leader_pgid: libc::pid_t,
    current_fg_pgid: &mut libc::pid_t,
    req_buf: *mut u8,
    req_cap: usize,
    argv_ptrs: *mut *const libc::c_char,
    envp_ptrs: *mut *const libc::c_char,
    children: &mut [ActiveChild],
    n_children: &mut usize,
) -> bool {
    unsafe {
        let mut received_fds = [-1 as libc::c_int; MAX_FDS];
        let mut n_recv_fds: usize = 0;

        let mut cmsg_buf = [0u8; 1024];
        let mut iov = libc::iovec {
            iov_base: req_buf.cast(),
            iov_len: 4096.min(req_cap),
        };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len() as _;

        let first_n = loop {
            let n = libc::recvmsg(sock, &mut msg, 0);
            if n < 0 {
                if get_errno() == libc::EINTR {
                    continue;
                }
                return false;
            }
            break n as usize;
        };
        if first_n == 0 {
            return false;
        }

        // Extract SCM_RIGHTS fds.
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let header_len = libc::CMSG_LEN(0) as usize;
                let total_cmsg = (*cmsg).cmsg_len as usize;
                if total_cmsg >= header_len {
                    let count = (total_cmsg - header_len) / std::mem::size_of::<libc::c_int>();
                    for i in 0..count {
                        let fd = std::ptr::read_unaligned(
                            data_ptr.add(i * std::mem::size_of::<libc::c_int>()).cast::<libc::c_int>(),
                        );
                        if n_recv_fds < MAX_FDS {
                            received_fds[n_recv_fds] = fd;
                            n_recv_fds += 1;
                        } else {
                            libc::close(fd);
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }

        // Read until we have at least the 4-byte total_len, then the full message.
        let mut have = first_n;
        while have < 4 {
            let n = libc::read(sock, req_buf.add(have).cast(), 4 - have);
            if n <= 0 {
                close_all(&received_fds[..n_recv_fds]);
                return false;
            }
            have += n as usize;
        }
        let total_len = read_u32_raw(req_buf, 0) as usize;
        if total_len < 12 || total_len > req_cap {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        }
        while have < total_len {
            let n = libc::read(sock, req_buf.add(have).cast(), total_len - have);
            if n <= 0 {
                if n < 0 && get_errno() == libc::EINTR {
                    continue;
                }
                close_all(&received_fds[..n_recv_fds]);
                return false;
            }
            have += n as usize;
        }

        let buf = std::slice::from_raw_parts(req_buf, total_len);
        let opcode = buf[4];
        if opcode == REQ_SET_FG {
            close_all(&received_fds[..n_recv_fds]);
            if total_len != 12 || n_recv_fds != 0 {
                send_errno_reply(sock, libc::EINVAL);
                return true;
            }
            reap_children(
                children,
                n_children,
                slave_fd,
                leader_pgid,
                current_fg_pgid,
            );
            let target_pgid = read_i32_slice(buf, 8);
            let mut valid = target_pgid == leader_pgid;
            if !valid && target_pgid > 0 {
                for c in &children[..*n_children] {
                    if c.pgid == target_pgid {
                        valid = true;
                        break;
                    }
                }
            }
            if !valid {
                send_errno_reply(sock, libc::ESRCH);
                return true;
            }
            if libc::tcsetpgrp(slave_fd, target_pgid) != 0 {
                send_errno_reply(sock, get_errno());
                return true;
            }
            *current_fg_pgid = target_pgid;
            for c in &mut children[..*n_children] {
                if c.pgid == target_pgid {
                    c.stopped = false;
                    c.took_fg = true;
                }
            }
            send_errno_reply(sock, 0);
            return true;
        }
        if opcode == REQ_DISOWN_PGID {
            close_all(&received_fds[..n_recv_fds]);
            if total_len != 12 || n_recv_fds != 0 {
                send_errno_reply(sock, libc::EINVAL);
                return true;
            }
            let target_pgid = read_i32_slice(buf, 8);
            if target_pgid > 0 {
                for c in &mut children[..*n_children] {
                    if c.pgid == target_pgid {
                        c.disowned = true;
                    }
                }
            }
            send_errno_reply(sock, 0);
            return true;
        }

        if opcode != REQ_SPAWN || total_len < 20 {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        }

        let pg_kind = buf[5];
        let take_fg = buf[6] != 0;
        let join_pgid = read_i32_slice(buf, 8);
        let n_child_fds = read_u32_slice(buf, 12) as usize;
        let mut pos = 16;

        if n_recv_fds != n_child_fds + 1 || pos + n_child_fds * 4 + 8 > total_len {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        }
        let done_fd = received_fds[0];
        let child_src_fds = &received_fds[1..n_recv_fds];

        let mut target_fds = [0 as libc::c_int; MAX_FDS];
        for slot in target_fds.iter_mut().take(n_child_fds) {
            *slot = read_i32_slice(buf, pos);
            pos += 4;
        }
        let argc = read_u32_slice(buf, pos) as usize;
        pos += 4;
        let envc = read_u32_slice(buf, pos) as usize;
        pos += 4;

        if argc == 0 || argc > MAX_ARGS_OR_ENV || envc > MAX_ARGS_OR_ENV {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        }

        let Some((prog_ptr, next_pos)) = next_cstr_ptr(buf, pos) else {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        };
        pos = next_pos;
        let Some((cwd_ptr, next_pos)) = next_cstr_ptr(buf, pos) else {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EINVAL, 0, 0);
            return true;
        };
        pos = next_pos;

        for i in 0..argc {
            let Some((p, np)) = next_cstr_ptr(buf, pos) else {
                close_all(&received_fds[..n_recv_fds]);
                send_spawn_reply(sock, libc::EINVAL, 0, 0);
                return true;
            };
            *argv_ptrs.add(i) = p;
            pos = np;
        }
        *argv_ptrs.add(argc) = std::ptr::null();

        for i in 0..envc {
            let Some((p, np)) = next_cstr_ptr(buf, pos) else {
                close_all(&received_fds[..n_recv_fds]);
                send_spawn_reply(sock, libc::EINVAL, 0, 0);
                return true;
            };
            *envp_ptrs.add(i) = p;
            pos = np;
        }
        *envp_ptrs.add(envc) = std::ptr::null();

        // Reject spawn before fork when the active child tracking table is full.
        if *n_children >= children.len() {
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, libc::EAGAIN, 0, 0);
            return true;
        }

        // Exec-error pipe (FD_CLOEXEC so EOF means execve succeeded).
        let mut err_pipe = [-1 as libc::c_int; 2];
        if libc::pipe(err_pipe.as_mut_ptr()) != 0 {
            let e = get_errno();
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, e, 0, 0);
            return true;
        }
        let _ = set_cloexec(err_pipe[0]);
        let _ = set_cloexec(err_pipe[1]);

        let child_pid = libc::fork();
        if child_pid < 0 {
            let e = get_errno();
            libc::close(err_pipe[0]);
            libc::close(err_pipe[1]);
            close_all(&received_fds[..n_recv_fds]);
            send_spawn_reply(sock, e, 0, 0);
            return true;
        }

        if child_pid == 0 {
            // Grandchild: configure pgid & foreground WHILE SIGTTOU is still SIG_IGN
            // (inherited from the leader) so POSIX never stops the grandchild with SIGTTOU
            // if it races ahead of the leader's tcsetpgrp call.
            libc::close(err_pipe[0]);
            libc::close(sock);
            libc::close(done_fd);

            if pg_kind == 1 && join_pgid > 0 {
                if libc::setpgid(0, join_pgid) != 0 {
                    let _ = libc::setpgid(0, 0);
                }
                if take_fg {
                    let _ = libc::tcsetpgrp(slave_fd, libc::getpgrp());
                }
            } else if pg_kind != 2 || take_fg {
                let _ = libc::setpgid(0, 0);
                if take_fg {
                    let _ = libc::tcsetpgrp(slave_fd, libc::getpgrp());
                }
            }

            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            libc::signal(libc::SIGTSTP, libc::SIG_DFL);
            libc::signal(libc::SIGTTIN, libc::SIG_DFL);
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);

            if *cwd_ptr != 0 && libc::chdir(cwd_ptr) != 0 {
                let e = get_errno().to_ne_bytes();
                let _ = libc::write(err_pipe[1], e.as_ptr().cast(), 4);
                libc::_exit(126);
            }

            // Stage all child fds above max(target_fds, 2) to prevent dup2 collisions, and
            // relocate err_pipe[1] first so a user redirection cannot overwrite it.
            let mut max_dst: libc::c_int = 2;
            for &d in &target_fds[..n_child_fds] {
                if d > max_dst {
                    max_dst = d;
                }
            }
            let mut err_write_fd = err_pipe[1];
            if err_write_fd <= max_dst {
                let relocated = libc::fcntl(err_write_fd, libc::F_DUPFD_CLOEXEC, max_dst + 1);
                if relocated < 0 {
                    let e = get_errno().to_ne_bytes();
                    let _ = libc::write(err_write_fd, e.as_ptr().cast(), 4);
                    libc::_exit(126);
                }
                libc::close(err_write_fd);
                err_write_fd = relocated;
            }
            let mut staged = [-1 as libc::c_int; MAX_FDS];
            for i in 0..n_child_fds {
                let tmp = libc::fcntl(child_src_fds[i], libc::F_DUPFD_CLOEXEC, max_dst + 1);
                if tmp < 0 {
                    let e = get_errno().to_ne_bytes();
                    let _ = libc::write(err_write_fd, e.as_ptr().cast(), 4);
                    libc::_exit(126);
                }
                staged[i] = tmp;
            }
            for &s in child_src_fds {
                libc::close(s);
            }
            for i in 0..n_child_fds {
                if libc::dup2(staged[i], target_fds[i]) < 0 {
                    let e = get_errno().to_ne_bytes();
                    let _ = libc::write(err_write_fd, e.as_ptr().cast(), 4);
                    libc::_exit(126);
                }
                libc::close(staged[i]);
            }

            // Close any standard stream (0, 1, 2) that was not explicitly provided -> /dev/null.
            for std_fd in 0..=2 {
                let mut present = false;
                for &d in &target_fds[..n_child_fds] {
                    if d == std_fd {
                        present = true;
                        break;
                    }
                }
                if !present {
                    let null_fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                    if null_fd >= 0 {
                        let _ = libc::dup2(null_fd, std_fd);
                        if null_fd != std_fd {
                            libc::close(null_fd);
                        }
                    }
                }
            }

            libc::execve(prog_ptr, argv_ptrs, envp_ptrs);
            let e = get_errno().to_ne_bytes();
            let _ = libc::write(err_write_fd, e.as_ptr().cast(), 4);
            libc::_exit(127);
        }

        // Leader parent branch: close child stdio fds & err_pipe write end.
        libc::close(err_pipe[1]);
        close_all(child_src_fds);

        let actual_pgid = if pg_kind == 1 && join_pgid > 0 {
            if libc::setpgid(child_pid, join_pgid) == 0 {
                join_pgid
            } else {
                let cur = libc::getpgid(child_pid);
                if cur == join_pgid {
                    join_pgid
                } else {
                    let _ = libc::setpgid(child_pid, child_pid);
                    child_pid
                }
            }
        } else if pg_kind == 2 && !take_fg {
            leader_pgid
        } else {
            let _ = libc::setpgid(child_pid, child_pid);
            child_pid
        };
        let prev_fg_pgid = *current_fg_pgid;
        if take_fg {
            let _ = libc::tcsetpgrp(slave_fd, actual_pgid);
            *current_fg_pgid = actual_pgid;
        }

        // Wait for exec_err_pipe EOF (exec succeeded) or 4-byte errno (exec failed).
        let mut exec_err_bytes = [0u8; 4];
        let mut err_have = 0;
        while err_have < 4 {
            let n = libc::read(
                err_pipe[0],
                exec_err_bytes[err_have..].as_mut_ptr().cast(),
                4 - err_have,
            );
            if n > 0 {
                err_have += n as usize;
            } else if n == 0 || get_errno() != libc::EINTR {
                break;
            }
        }
        libc::close(err_pipe[0]);

        if err_have == 4 {
            let exec_errno = i32::from_ne_bytes(exec_err_bytes);
            let mut status: libc::c_int = 0;
            libc::waitpid(child_pid, &mut status, 0);
            if take_fg && *current_fg_pgid == actual_pgid {
                let mut pgid_still_live = false;
                for c in &children[..*n_children] {
                    if c.pgid == actual_pgid && !c.stopped {
                        pgid_still_live = true;
                        break;
                    }
                }
                if !pgid_still_live {
                    let mut prev_live = prev_fg_pgid == leader_pgid;
                    if !prev_live {
                        for c in &children[..*n_children] {
                            if c.pgid == prev_fg_pgid && !c.stopped {
                                prev_live = true;
                                break;
                            }
                        }
                    }
                    if prev_live {
                        let _ = libc::tcsetpgrp(slave_fd, prev_fg_pgid);
                        *current_fg_pgid = prev_fg_pgid;
                    } else {
                        restore_fg_pgid(
                            &children[..*n_children],
                            slave_fd,
                            leader_pgid,
                            current_fg_pgid,
                        );
                    }
                }
            }
            libc::close(done_fd);
            send_spawn_reply(sock, exec_errno, 0, 0);
            return true;
        }

        children[*n_children] = ActiveChild {
            pid: child_pid,
            pgid: actual_pgid,
            done_fd,
            took_fg: take_fg,
            stopped: false,
            disowned: false,
        };
        *n_children += 1;

        send_spawn_reply(sock, 0, child_pid, actual_pgid);
        true
    }
}

unsafe fn send_errno_reply(sock: libc::c_int, err_no: i32) {
    let bytes = err_no.to_ne_bytes();
    let mut off = 0;
    while off < 4 {
        let n = unsafe { libc::write(sock, bytes[off..].as_ptr().cast(), 4 - off) };
        if n > 0 {
            off += n as usize;
        } else if n < 0 && unsafe { get_errno() } == libc::EINTR {
            continue;
        } else {
            break;
        }
    }
}

unsafe fn send_spawn_reply(sock: libc::c_int, err_no: i32, pid: i32, pgid: i32) {
    let mut resp = [0u8; 12];
    resp[0..4].copy_from_slice(&err_no.to_ne_bytes());
    resp[4..8].copy_from_slice(&pid.to_ne_bytes());
    resp[8..12].copy_from_slice(&pgid.to_ne_bytes());
    let mut off = 0;
    while off < 12 {
        let n = unsafe { libc::write(sock, resp[off..].as_ptr().cast(), 12 - off) };
        if n > 0 {
            off += n as usize;
        } else if n < 0 && unsafe { get_errno() } == libc::EINTR {
            continue;
        } else {
            break;
        }
    }
}

unsafe fn close_all(fds: &[libc::c_int]) {
    for &fd in fds {
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

unsafe fn next_cstr_ptr(buf: &[u8], start: usize) -> Option<(*const libc::c_char, usize)> {
    let mut i = start;
    while i < buf.len() {
        if buf[i] == 0 {
            return Some((buf[start..].as_ptr().cast::<libc::c_char>(), i + 1));
        }
        i += 1;
    }
    None
}

unsafe fn read_u32_raw(ptr: *const u8, off: usize) -> u32 {
    let mut b = [0u8; 4];
    unsafe {
        std::ptr::copy_nonoverlapping(ptr.add(off), b.as_mut_ptr(), 4);
    }
    u32::from_ne_bytes(b)
}

fn read_u32_slice(buf: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_i32_slice(buf: &[u8], off: usize) -> i32 {
    i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[cfg(target_os = "macos")]
unsafe fn get_errno() -> libc::c_int {
    unsafe { *libc::__error() }
}

#[cfg(target_os = "linux")]
unsafe fn get_errno() -> libc::c_int {
    unsafe { *libc::__errno_location() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct PgidCleanup(libc::pid_t);
    impl Drop for PgidCleanup {
        fn drop(&mut self) {
            if self.0 > 0 {
                unsafe {
                    libc::kill(-self.0, libc::SIGKILL);
                }
            }
        }
    }

    fn open_pty_pair() -> (OwnedFd, OwnedFd) {
        let mut master_raw: libc::c_int = -1;
        let mut slave_raw: libc::c_int = -1;
        let rc = unsafe {
            libc::openpty(
                &mut master_raw,
                &mut slave_raw,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty failed: {}", io::Error::last_os_error());
        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
        set_cloexec(master.as_raw_fd()).unwrap();
        set_cloexec(slave.as_raw_fd()).unwrap();
        (master, slave)
    }

    fn pty_fg_pgid(master: &OwnedFd) -> libc::pid_t {
        let mut pgid: libc::pid_t = -1;
        let rc = unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPGRP as _, &mut pgid) };
        assert_eq!(rc, 0, "TIOCGPGRP failed: {}", io::Error::last_os_error());
        pgid
    }

    fn make_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_cloexec(rx.as_raw_fd()).unwrap();
        set_cloexec(tx.as_raw_fd()).unwrap();
        (rx, tx)
    }

    fn spawn_cmd(
        leader: &PtySessionLeader,
        program: &[u8],
        args: &[&str],
        pg_mode: LeaderPgMode,
        fds: &[(libc::c_int, libc::c_int)],
    ) -> io::Result<SpawnedChild> {
        let arg_strings: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let req = LeaderSpawnRequest {
            program,
            argv0: program,
            args: &arg_strings,
            env: &[],
            cwd: b"/",
            pg_mode,
            fds,
        };
        leader.spawn_child(&req)
    }

    fn wait_pid_gone(pid: libc::pid_t, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn execve_failure_restores_pty_foreground_pgid() {
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();
        let leader_pgid = pty_fg_pgid(&master);
        assert_eq!(leader_pgid, leader.leader_pid);

        // Case A: no prior foreground child; failed execve must restore leader_pgid.
        let err = spawn_cmd(
            &leader,
            b"/nonexistent_nvsh_pty_leader_binary_xyz",
            &[],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .err()
        .expect("nonexistent program must fail");
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(
            pty_fg_pgid(&master),
            leader_pgid,
            "execve failure must restore PTY foreground to leader_pgid"
        );

        // Case B: live foreground child exists; failed execve must restore its pgid.
        let c1 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let _g1 = PgidCleanup(c1.pgid);
        assert_eq!(pty_fg_pgid(&master), c1.pgid);

        let err2 = spawn_cmd(
            &leader,
            b"/nonexistent_nvsh_pty_leader_binary_xyz",
            &[],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .err()
        .expect("nonexistent program must fail");
        assert_eq!(err2.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(
            pty_fg_pgid(&master),
            c1.pgid,
            "execve failure must restore PTY foreground to existing live fg pgid"
        );

        unsafe {
            libc::kill(-c1.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(c1.done_rx).unwrap();
        assert_eq!(pty_fg_pgid(&master), leader_pgid);
    }

    #[test]
    fn distinct_foreground_pgids_restore_fg_on_reap() {
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();
        let leader_pgid = pty_fg_pgid(&master);

        // Part 1: two distinct NewFg children; second exits first -> fg must revert to first.
        let c1 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let _g1 = PgidCleanup(c1.pgid);
        assert_eq!(pty_fg_pgid(&master), c1.pgid);

        let c2 = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "exit 0"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        assert_ne!(c2.pgid, c1.pgid);
        let status2 = wait_done_status(c2.done_rx).unwrap();
        assert!(status2.success());
        assert_eq!(
            pty_fg_pgid(&master),
            c1.pgid,
            "reaping newer fg child must restore PTY foreground to remaining live fg child"
        );

        unsafe {
            libc::kill(-c1.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(c1.done_rx).unwrap();
        assert_eq!(pty_fg_pgid(&master), leader_pgid);

        // Part 2: first exits while second is still foreground -> must NOT clobber second's fg.
        let ca = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let _ga = PgidCleanup(ca.pgid);
        let cb = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let _gb = PgidCleanup(cb.pgid);
        assert_eq!(pty_fg_pgid(&master), cb.pgid);

        unsafe {
            libc::kill(-ca.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(ca.done_rx).unwrap();
        assert_eq!(
            pty_fg_pgid(&master),
            cb.pgid,
            "reaping older fg child must not clobber current fg child"
        );

        unsafe {
            libc::kill(-cb.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(cb.done_rx).unwrap();
        assert_eq!(pty_fg_pgid(&master), leader_pgid);
    }

    #[test]
    fn join_fg_pipeline_child_receives_sighup_on_leader_drop() {
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();

        // Child 1: group leader of pgid1.
        let c1 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let pgid1 = c1.pgid;
        let _g1 = PgidCleanup(pgid1);

        // Child 2: joins pgid1, prints its own PID, then execs sleep 30.
        let (pid_rx, pid_tx) = make_pipe();
        let c2 = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "echo $$; exec /bin/sleep 30"],
            LeaderPgMode::Join {
                pgid: pgid1,
                take_foreground: true,
            },
            &[(1, pid_tx.as_raw_fd())],
        )
        .unwrap();
        drop(pid_tx);
        assert_eq!(c2.pgid, pgid1);

        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = unsafe { libc::read(pid_rx.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
            assert!(n > 0, "failed reading child 2 pid from pipe");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let pid2: libc::pid_t = std::str::from_utf8(&line).unwrap().trim().parse().unwrap();
        assert_ne!(pid2, pgid1, "child 2 must have distinct pid from group leader");

        // Kill ONLY group leader pid (not -pgid1) and wait for leader to reap it.
        unsafe {
            libc::kill(pgid1, libc::SIGKILL);
        }
        let _ = wait_done_status(c1.done_rx).unwrap();

        // Spawn Child 3 as NewFg so kernel exit SIGHUP targets pgid3, NOT pgid1.
        let c3 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let pgid3 = c3.pgid;
        let _g3 = PgidCleanup(pgid3);
        assert_eq!(pty_fg_pgid(&master), pgid3);
        assert_ne!(pgid3, pgid1);

        // Drop PTY before leader (matching ShellEngine::drop) and drop leader.
        drop(master);
        drop(slave);
        drop(leader);

        assert!(
            wait_pid_gone(pid2, Duration::from_secs(2)),
            "JoinFg pipeline child (pid={pid2}, pgid={pgid1}) must receive SIGHUP on leader teardown"
        );
        assert!(
            wait_pid_gone(pgid3, Duration::from_secs(2)),
            "foreground child (pgid={pgid3}) must terminate on leader teardown"
        );
    }

    #[test]
    fn table_full_returns_eagain_without_spawning_untracked_child() {
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn_with_max_children(slave.as_raw_fd(), 2).unwrap();
        let leader_pgid = pty_fg_pgid(&master);

        let c1 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: false,
            },
            &[],
        )
        .unwrap();
        let _g1 = PgidCleanup(c1.pgid);

        let c2 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: false,
            },
            &[],
        )
        .unwrap();
        let _g2 = PgidCleanup(c2.pgid);

        // Table is now full (2/2). Spawning a 3rd child must fail with EAGAIN before fork
        // and close transferred fds without leaking or running the child.
        let (out_rx, out_tx) = make_pipe();
        let res3 = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "echo leaked; sleep 30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[(1, out_tx.as_raw_fd())],
        );
        drop(out_tx);

        let err = match res3 {
            Err(e) => e,
            Ok(c3) => {
                let _g3 = PgidCleanup(c3.pgid);
                panic!("expected EAGAIN when active child table is full, got Ok(pgid={})", c3.pgid);
            }
        };
        assert_eq!(err.raw_os_error(), Some(libc::EAGAIN));
        assert_eq!(
            pty_fg_pgid(&master),
            leader_pgid,
            "table-full rejection must not alter PTY foreground pgid"
        );

        // Pipe write end must be closed immediately by leader (0 bytes, no leak).
        let mut pfd = libc::pollfd {
            fd: out_rx.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, 500) };
        assert!(prc > 0, "transferred fd was leaked by leader on EAGAIN");
        let mut buf = [0u8; 32];
        let n = unsafe { libc::read(out_rx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(n, 0, "table-full child must never execute");

        // Free one slot; child 1 delivers real status and a new spawn now succeeds.
        unsafe {
            libc::kill(-c1.pgid, libc::SIGKILL);
        }
        let s1 = wait_done_status(c1.done_rx).unwrap();
        assert_eq!(s1.signal(), Some(libc::SIGKILL));

        let c4 = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "exit 7"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let s4 = wait_done_status(c4.done_rx).unwrap();
        assert_eq!(s4.code(), Some(7));
        assert_eq!(pty_fg_pgid(&master), leader_pgid);

        unsafe {
            libc::kill(-c2.pgid, libc::SIGKILL);
        }
        let s2 = wait_done_status(c2.done_rx).unwrap();
        assert_eq!(s2.signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn dead_join_pgid_and_bg_joined_by_fg_restore_cleanly() {
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();
        let leader_pgid = pty_fg_pgid(&master);

        // Part 1: JoinFg targeting an already-reaped PGID falls back to own PGID.
        let c1 = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "exit 0"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let dead_pgid = c1.pgid;
        assert!(wait_done_status(c1.done_rx).unwrap().success());
        assert_eq!(pty_fg_pgid(&master), leader_pgid);

        let c2 = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::Join {
                pgid: dead_pgid,
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let _g2 = PgidCleanup(c2.pgid);
        assert_ne!(
            c2.pgid, dead_pgid,
            "JoinFg on dead PGID must fall back to child's own PGID"
        );
        assert_eq!(pty_fg_pgid(&master), c2.pgid);

        unsafe {
            libc::kill(-c2.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(c2.done_rx).unwrap();
        assert_eq!(pty_fg_pgid(&master), leader_pgid);

        // Part 2: NewBg joined by JoinFg -> when JoinFg exits, pgid stays live via NewBg;
        // when NewBg later exits, leader_pgid must still be restored.
        let bg = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: false,
            },
            &[],
        )
        .unwrap();
        let _gbg = PgidCleanup(bg.pgid);
        assert_eq!(pty_fg_pgid(&master), leader_pgid);

        let fg_join = spawn_cmd(
            &leader,
            b"/bin/sh",
            &["-c", "exit 0"],
            LeaderPgMode::Join {
                pgid: bg.pgid,
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        assert_eq!(fg_join.pgid, bg.pgid);
        assert!(wait_done_status(fg_join.done_rx).unwrap().success());
        assert_eq!(pty_fg_pgid(&master), bg.pgid);

        unsafe {
            libc::kill(-bg.pgid, libc::SIGKILL);
        }
        let _ = wait_done_status(bg.done_rx).unwrap();
        assert_eq!(
            pty_fg_pgid(&master),
            leader_pgid,
            "reaping last child of current foreground PGID must restore leader_pgid even if it started as NewBg"
        );
    }

    #[test]
    fn stop_resume_restop_exit_cycles_and_set_foreground_validation() {
        for _run in 0..5 {
            let (master, slave) = open_pty_pair();
            let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();
            let leader_pgid = pty_fg_pgid(&master);

            let c = spawn_cmd(
                &leader,
                b"/bin/sleep",
                &["30"],
                LeaderPgMode::New {
                    take_foreground: true,
                },
                &[],
            )
            .unwrap();
            let _g = PgidCleanup(c.pgid);
            assert!(c.pid > 0);
            assert_eq!(pty_fg_pgid(&master), c.pgid);

            // 1. SIGTSTP -> Stopped + foreground restored to leader.
            assert_eq!(unsafe { libc::kill(-c.pgid, libc::SIGTSTP) }, 0);
            match read_status_event(c.done_rx.as_raw_fd()).unwrap() {
                Some(ChildStatusEvent::Stopped(sig)) => assert_eq!(sig, libc::SIGTSTP),
                other => panic!("expected first Stopped(SIGTSTP), got {other:?}"),
            }
            assert_eq!(pty_fg_pgid(&master), leader_pgid);

            // 2. set_foreground + SIGCONT -> foreground becomes c.pgid.
            leader.set_foreground(c.pgid).unwrap();
            assert_eq!(pty_fg_pgid(&master), c.pgid);
            assert_eq!(unsafe { libc::kill(-c.pgid, libc::SIGCONT) }, 0);

            // 3. Second SIGTSTP -> Stopped + foreground restored to leader again.
            assert_eq!(unsafe { libc::kill(-c.pgid, libc::SIGTSTP) }, 0);
            match read_status_event(c.done_rx.as_raw_fd()).unwrap() {
                Some(ChildStatusEvent::Stopped(sig)) => assert_eq!(sig, libc::SIGTSTP),
                other => panic!("expected second Stopped(SIGTSTP), got {other:?}"),
            }
            assert_eq!(pty_fg_pgid(&master), leader_pgid);

            // 4. set_foreground + SIGKILL -> Exited + EOF + fg restored.
            leader.set_foreground(c.pgid).unwrap();
            assert_eq!(unsafe { libc::kill(-c.pgid, libc::SIGKILL) }, 0);
            match read_status_event(c.done_rx.as_raw_fd()).unwrap() {
                Some(ChildStatusEvent::Exited(st)) => assert_eq!(st.signal(), Some(libc::SIGKILL)),
                other => panic!("expected Exited(SIGKILL), got {other:?}"),
            }
            assert_eq!(read_status_event(c.done_rx.as_raw_fd()).unwrap(), None);
            assert_eq!(pty_fg_pgid(&master), leader_pgid);
        }

        // Teardown kills stopped child via SIGHUP + SIGCONT instead of leaving it lingering.
        let (master, slave) = open_pty_pair();
        let leader = PtySessionLeader::spawn(slave.as_raw_fd()).unwrap();
        let stopped = spawn_cmd(
            &leader,
            b"/bin/sleep",
            &["30"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let stopped_pid = stopped.pid;
        assert_eq!(unsafe { libc::kill(-stopped.pgid, libc::SIGTSTP) }, 0);
        assert!(matches!(
            read_status_event(stopped.done_rx.as_raw_fd()).unwrap(),
            Some(ChildStatusEvent::Stopped(_))
        ));
        drop(master);
        drop(slave);
        drop(leader);
        assert!(
            wait_pid_gone(stopped_pid, Duration::from_secs(2)),
            "leader teardown must terminate stopped child pid={stopped_pid}"
        );

        // set_foreground rejects dead PGID with ESRCH.
        let (_m2, s2) = open_pty_pair();
        let leader2 = PtySessionLeader::spawn(s2.as_raw_fd()).unwrap();
        let short = spawn_cmd(
            &leader2,
            b"/bin/sh",
            &["-c", "exit 0"],
            LeaderPgMode::New {
                take_foreground: true,
            },
            &[],
        )
        .unwrap();
        let dead_pgid = short.pgid;
        assert!(wait_done_status(short.done_rx).unwrap().success());
        let err = leader2
            .set_foreground(dead_pgid)
            .expect_err("dead PGID must be rejected");
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }
}
