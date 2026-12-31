--------------------------- MODULE PtyLeaderProtocol ---------------------------
(*
 * Formal TLA+ specification of nvsh's persistent PTY session leader protocol
 * across two OS processes and async parent tasks:
 *   1. Parent process: PtySessionLeader + NvshProcessLauncher + KillPgidOnDrop
 *      (src/shell/pty_leader.rs, src/shell/mod.rs, src/shell/pty.rs)
 *   2. Forked persistent session leader: session_leader_main,
 *      handle_spawn_request, reap_children, leader_sigchld_handler
 *      (src/shell/pty_leader.rs)
 *   3. OS kernel semantics: process lifecycle, POSIX setpgid/tcsetpgrp,
 *      SIGCHLD self-pipe wakeup, done_pipe EOF vs 4-byte wstatus, session-leader
 *      exit SIGHUP to foreground process group.
 *
 * Synced to git commit: 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37
 *
 * Core promises checked:
 *   - ForegroundPgidAlwaysLive:
 *       Whenever the leader is alive and pty_fg_pgid # LeaderPgid, there exists
 *       at least one live (unreaped) child process in pty_fg_pgid.
 *   - EverySpawnedChildTrackedUntilReaped:
 *       Whenever the leader is alive, replied errno = 0 for a child, and that
 *       child is not yet reaped, it is tracked in children with an open done_fd.
 *   - NoDoneFdLeakAfterTeardown:
 *       Once the leader has exited and all spawn RPCs settled, zero done_fds
 *       remain open in the leader and every spawned child either exited/reaped
 *       or received SIGHUP/SIGKILL.
 *   - ReapedChildDeliversStatus:
 *       Whenever a child is reaped normally while the leader is alive, the
 *       parent's done_rx receives a real 4-byte exit status (not premature EOF).
 *   - NoLeaderDoneFdLeak:
 *       The leader never holds an open done_fd outside its children table, and
 *       holds zero open done_fds after teardown.
 *   - ExecFailureNeverTrackedOrZombie:
 *       Whenever execve fails (errno # 0), the failed grandchild is reaped
 *       synchronously, its done_fd is closed, and it never enters children.
 *   - NoSpuriousKillAfterNormalExit:
 *       Once wait_done_status receives a 4-byte status, KillPgidOnDrop is
 *       disarmed and never sends SIGKILL to -pgid.
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    MaxChildren,    \* Max child spawns in a trace, e.g. 3
    MaxTableCap,    \* Bounded MAX_ACTIVE_CHILDREN (pty_leader.rs:27), e.g. 2
    PgModes         \* Subset of {"NewFg", "NewBg", "JoinFg", "JoinBg", "InheritFg", "InheritBg"}

ASSUME MaxChildren >= 1
    /\ MaxTableCap >= 1
    /\ PgModes \subseteq {"NewFg", "NewBg", "JoinFg", "JoinBg", "InheritFg", "InheritBg"}
    /\ PgModes # {}

Children   == 1..MaxChildren
LeaderPgid == MaxChildren + 1
ValidPgids == Children \cup {LeaderPgid}
OptPgid    == {0} \cup ValidPgids
OptPid     == 0..MaxChildren

DefaultReq   == [mode |-> "None", join_pgid |-> 0, kill_on_drop |-> FALSE]
DefaultReply == [errno |-> 0, pid |-> 0, pgid |-> 0]

VARIABLES
    \* --- Kernel / PTY / child process table ---
    pty_fg_pgid,         \* ValidPgids: controlling PTY foreground pgid (tcgetpgrp)
    child_state,         \* [Children -> {"Unused", "Running", "Zombie", "Reaped"}]
    child_pgid,          \* [Children -> OptPgid] (actual kernel pgid of child)
    child_signaled,      \* [Children -> BOOLEAN] (received SIGHUP or SIGKILL)
    sigchld_pending,     \* BOOLEAN: SIGCHLD self-pipe wakeup pending (sig_rx/sig_tx)

    \* --- Socketpair RPC & leader lifecycle (PtySessionLeader) ---
    next_pid,            \* 1..(MaxChildren + 1): monotonic fork() PID allocator
    sock_open,           \* BOOLEAN: FALSE after Drop::drop shutdown(SHUT_RDWR)
    leader_state,        \* {"Alive", "Exited"}
    rpc_state,           \* {"Idle", "ReqSent", "ReplySent"} (serialized by Mutex)
    in_flight_req,       \* Request payload on socketpair while rpc_state # "Idle"
    in_flight_reply,     \* 12-byte [errno, pid, pgid] reply while rpc_state = "ReplySent"

    \* --- Leader internal tracking table & done_pipe ---
    children,            \* Seq([pid: Children, pgid: ValidPgids, took_fg: BOOLEAN]), Len <= MaxTableCap
    leader_done_fd,      \* [Children -> {"None", "Open", "Closed"}] (leader write end)
    done_pipe_buf,       \* [Children -> {"Empty", "Status"}] (4-byte wstatus in pipe)
    spawn_replied_ok,    \* [Children -> BOOLEAN] (leader sent errno = 0 reply)
    reaped_while_alive,  \* [Children -> BOOLEAN] (reaped by reap_children while Alive)

    \* --- Parent per-child future & KillPgidOnDrop (src/shell/mod.rs) ---
    parent_child,        \* [Children -> {"None", "Waiting", "GotStatus", "GotEof", "DroppedEarly"}]
    parent_child_pgid,   \* [Children -> OptPgid] (SpawnedChild.pgid)
    parent_kill_on_drop, \* [Children -> BOOLEAN] (LaunchRequest.kill_on_drop)
    parent_sent_sigkill  \* [Children -> BOOLEAN] (KillPgidOnDrop fired SIGKILL)

vars == <<
    pty_fg_pgid, child_state, child_pgid, child_signaled, sigchld_pending,
    next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
    children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
    parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
>>

-----------------------------------------------------------------------------
\* Helpers

IsFgMode(m)   == m \in {"NewFg", "JoinFg", "InheritFg"}
IsJoinMode(m) == m \in {"JoinFg", "JoinBg"}

\* In POSIX, a process group exists in the session iff it is LeaderPgid (while leader
\* is alive) or at least one unreaped (Running or Zombie) child belongs to it.
PgrpLive(pg) ==
    \/ (pg = LeaderPgid /\ leader_state = "Alive")
    \/ \E p \in Children :
           child_state[p] \in {"Running", "Zombie"} /\ child_pgid[p] = pg

\* Exact swap-remove in reap_children (src/shell/pty_leader.rs:597-598):
\*   *n_children -= 1;
\*   children[i] = children[*n_children];
SwapRemove(seq, idx) ==
    LET n == Len(seq) IN
    IF idx = n
    THEN SubSeq(seq, 1, n - 1)
    ELSE [j \in 1..(n - 1) |-> IF j = idx THEN seq[n] ELSE seq[j]]

\* PGIDs previously handed back to brush-core (available as ProcessGroup::Join(pgid)).
JoinablePgids ==
    { child_pgid[p] : p \in { q \in Children :
        spawn_replied_ok[q] /\ child_pgid[q] \in Children } }

TrackedPids == { children[i].pid : i \in 1..Len(children) }

\* Matches restore_fg_pgid in src/shell/pty_leader.rs:
\* scan children in reverse for the most recently tracked took_fg child, else LeaderPgid.
FallbackFgPgid(seq) ==
    LET fg_idxs == { i \in 1..Len(seq) : seq[i].took_fg } IN
    IF fg_idxs = {}
    THEN LeaderPgid
    ELSE LET last_idx == CHOOSE i \in fg_idxs : \A j \in fg_idxs : j <= i
         IN seq[last_idx].pgid

TypeOK ==
    /\ pty_fg_pgid \in ValidPgids
    /\ child_state \in [Children -> {"Unused", "Running", "Zombie", "Reaped"}]
    /\ child_pgid \in [Children -> OptPgid]
    /\ child_signaled \in [Children -> BOOLEAN]
    /\ sigchld_pending \in BOOLEAN
    /\ next_pid \in 1..(MaxChildren + 1)
    /\ sock_open \in BOOLEAN
    /\ leader_state \in {"Alive", "Exited"}
    /\ rpc_state \in {"Idle", "ReqSent", "ReplySent"}
    /\ in_flight_req.mode \in ({"None"} \cup PgModes)
    /\ in_flight_req.join_pgid \in OptPgid
    /\ in_flight_req.kill_on_drop \in BOOLEAN
    /\ in_flight_reply.errno \in {0, 1}
    /\ in_flight_reply.pid \in OptPid
    /\ in_flight_reply.pgid \in OptPgid
    /\ Len(children) <= MaxTableCap
    /\ \A i \in 1..Len(children) :
           /\ children[i].pid \in Children
           /\ children[i].pgid \in ValidPgids
           /\ children[i].took_fg \in BOOLEAN
    /\ leader_done_fd \in [Children -> {"None", "Open", "Closed"}]
    /\ done_pipe_buf \in [Children -> {"Empty", "Status"}]
    /\ spawn_replied_ok \in [Children -> BOOLEAN]
    /\ reaped_while_alive \in [Children -> BOOLEAN]
    /\ parent_child \in [Children -> {"None", "Waiting", "GotStatus", "GotEof", "DroppedEarly"}]
    /\ parent_child_pgid \in [Children -> OptPgid]
    /\ parent_kill_on_drop \in [Children -> BOOLEAN]
    /\ parent_sent_sigkill \in [Children -> BOOLEAN]

-----------------------------------------------------------------------------
\* Initial state: immediately after PtySessionLeader::spawn (pty_leader.rs:66-149)
\* completes setsid() + TIOCSCTTY + tcsetpgrp(slave_fd, leader_pgid) + 1-byte ack.

Init ==
    /\ pty_fg_pgid         = LeaderPgid
    /\ child_state         = [c \in Children |-> "Unused"]
    /\ child_pgid          = [c \in Children |-> 0]
    /\ child_signaled      = [c \in Children |-> FALSE]
    /\ sigchld_pending     = FALSE
    /\ next_pid            = 1
    /\ sock_open           = TRUE
    /\ leader_state        = "Alive"
    /\ rpc_state           = "Idle"
    /\ in_flight_req       = DefaultReq
    /\ in_flight_reply     = DefaultReply
    /\ children            = <<>>
    /\ leader_done_fd      = [c \in Children |-> "None"]
    /\ done_pipe_buf       = [c \in Children |-> "Empty"]
    /\ spawn_replied_ok    = [c \in Children |-> FALSE]
    /\ reaped_while_alive  = [c \in Children |-> FALSE]
    /\ parent_child        = [c \in Children |-> "None"]
    /\ parent_child_pgid   = [c \in Children |-> 0]
    /\ parent_kill_on_drop = [c \in Children |-> FALSE]
    /\ parent_sent_sigkill = [c \in Children |-> FALSE]

-----------------------------------------------------------------------------
\* 1. Parent: NvshProcessLauncher::spawn -> PtySessionLeader::spawn_child
\*    (src/shell/mod.rs:70-124, src/shell/pty_leader.rs:152-238)
\*    Acquires Arc<Mutex<PtySessionLeader>>, creates done_pipe, sends request +
\*    done_tx over Unix socketpair via SCM_RIGHTS, drops parent done_tx, and
\*    blocks in read_exact_fd waiting for the 12-byte response.

ParentSendSpawnReq(mode, join_pg, kill_on_drop) ==
    /\ sock_open
    /\ rpc_state = "Idle"
    /\ next_pid <= MaxChildren
    /\ mode \in PgModes
    /\ kill_on_drop \in BOOLEAN
    /\ IF IsJoinMode(mode)
       THEN join_pg \in JoinablePgids
       ELSE join_pg = 0
    /\ rpc_state'     = "ReqSent"
    /\ in_flight_req' = [mode |-> mode, join_pgid |-> join_pg, kill_on_drop |-> kill_on_drop]
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, child_signaled, sigchld_pending,
           next_pid, sock_open, leader_state, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
\* 2. Leader: handle_spawn_request (src/shell/pty_leader.rs)
\*    Receives request + done_fd:
\*      - If *n_children >= children.len() (table full BEFORE fork):
\*          close all received fds (including done_fd), send_spawn_reply(EAGAIN, 0, 0).
\*      - Otherwise forks grandchild c = next_pid, configures setpgid (falling back
\*        to own pid if Join target PGID is dead) + tcsetpgrp, waits on err_pipe:
\*        - exec_ok = FALSE (err_have == 4):
\*            waitpid(c), restore tcsetpgrp to prev_fg_pgid (if live) or FallbackFgPgid,
\*            close(done_fd), send_spawn_reply(errno != 0, 0, 0).
\*        - exec_ok = TRUE:
\*            insert [pid, pgid, took_fg] into children, send_spawn_reply(0, c, actual_pgid).

LeaderHandleSpawnRequest(exec_ok) ==
    /\ leader_state = "Alive"
    /\ rpc_state = "ReqSent"
    /\ exec_ok \in BOOLEAN
    /\ IF Len(children) >= MaxTableCap THEN
         \* Pre-fork table-full guard: reject with EAGAIN without forking or mutating fg pgid.
         /\ rpc_state'       = "ReplySent"
         /\ in_flight_reply' = [errno |-> 1, pid |-> 0, pgid |-> 0]
         /\ UNCHANGED <<
                next_pid, pty_fg_pgid, child_state, child_pgid,
                children, leader_done_fd, spawn_replied_ok
            >>
       ELSE
         LET c       == next_pid
             mode    == in_flight_req.mode
             join_pg == in_flight_req.join_pgid
             take_fg == IsFgMode(mode)
             \* Actual kernel pgid after setpgid in grandchild/leader:
             \* Join falls back to child_pid if join_pg is no longer live.
             actual_child_pgid ==
                 CASE mode \in {"NewFg", "NewBg", "InheritFg"} -> c
                   [] mode = "InheritBg" -> LeaderPgid
                   [] IsJoinMode(mode) -> IF PgrpLive(join_pg) THEN join_pg ELSE c
             prev_fg_pgid == pty_fg_pgid
             after_fg_pgid == IF take_fg THEN actual_child_pgid ELSE prev_fg_pgid
             pgid_live_in_table == \E i \in 1..Len(children) : children[i].pgid = actual_child_pgid
             prev_live_in_table ==
                 prev_fg_pgid = LeaderPgid
                 \/ \E i \in 1..Len(children) : children[i].pgid = prev_fg_pgid
             restored_on_err_fg ==
                 IF take_fg /\ after_fg_pgid = actual_child_pgid /\ ~pgid_live_in_table THEN
                   IF prev_live_in_table THEN prev_fg_pgid ELSE FallbackFgPgid(children)
                 ELSE after_fg_pgid
         IN
         /\ next_pid'   = next_pid + 1
         /\ child_pgid' = [child_pgid EXCEPT ![c] = actual_child_pgid]
         /\ rpc_state'  = "ReplySent"
         /\ IF ~exec_ok THEN
              /\ pty_fg_pgid'     = restored_on_err_fg
              /\ child_state'     = [child_state EXCEPT ![c] = "Reaped"]
              /\ leader_done_fd'  = [leader_done_fd EXCEPT ![c] = "Closed"]
              /\ in_flight_reply' = [errno |-> 1, pid |-> 0, pgid |-> 0]
              /\ UNCHANGED <<children, spawn_replied_ok>>
            ELSE
              /\ pty_fg_pgid'      = after_fg_pgid
              /\ child_state'      = [child_state EXCEPT ![c] = "Running"]
              /\ spawn_replied_ok' = [spawn_replied_ok EXCEPT ![c] = TRUE]
              /\ in_flight_reply'  = [errno |-> 0, pid |-> c, pgid |-> actual_child_pgid]
              /\ children'         = Append(children, [pid |-> c, pgid |-> actual_child_pgid, took_fg |-> take_fg])
              /\ leader_done_fd'   = [leader_done_fd EXCEPT ![c] = "Open"]
    /\ UNCHANGED <<
           child_signaled, sigchld_pending, sock_open, leader_state, in_flight_req,
           done_pipe_buf, reaped_while_alive,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
\* 3. Parent: receives 12-byte spawn reply and constructs ChildProcess future
\*    (src/shell/pty_leader.rs:239-250, src/shell/mod.rs:120-149)

ParentRecvSpawnReply ==
    /\ rpc_state = "ReplySent"
    /\ rpc_state'       = "Idle"
    /\ in_flight_req'   = DefaultReq
    /\ in_flight_reply' = DefaultReply
    /\ IF in_flight_reply.errno = 0 THEN
         LET c == in_flight_reply.pid IN
         /\ parent_child'        = [parent_child EXCEPT ![c] = "Waiting"]
         /\ parent_child_pgid'   = [parent_child_pgid EXCEPT ![c] = in_flight_reply.pgid]
         /\ parent_kill_on_drop' = [parent_kill_on_drop EXCEPT ![c] = in_flight_req.kill_on_drop]
       ELSE
         UNCHANGED <<parent_child, parent_child_pgid, parent_kill_on_drop>>
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, child_signaled, sigchld_pending,
           next_pid, sock_open, leader_state,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
\* 4. Kernel: running child exits -> becomes Zombie (while leader alive) and
\*    delivers SIGCHLD wakeup byte to self-pipe (pty_leader.rs:456-464).

ChildExit(c) ==
    /\ c \in Children
    /\ child_state[c] = "Running"
    /\ child_state'     = [child_state EXCEPT ![c] =
                              IF leader_state = "Alive" THEN "Zombie" ELSE "Reaped"]
    /\ sigchld_pending' = IF leader_state = "Alive" THEN TRUE ELSE sigchld_pending
    /\ UNCHANGED <<
           pty_fg_pgid, child_pgid, child_signaled,
           next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
\* 5. Leader: reap_children (src/shell/pty_leader.rs:577-616)
\*    Triggered by SIGCHLD self-pipe wakeup (pty_leader.rs:538-542), poll EINTR
\*    (532-534), or end-of-loop / timeout (562). Reaps one Zombie via waitpid(-1, WNOHANG),
\*    writes 4-byte wstatus to done_fd, closes done_fd, swap-removes slot, and
\*    restores tcsetpgrp(slave_fd, leader_pgid) iff restore_fg /\ ~any_fg.

LeaderReapChild(c) ==
    /\ leader_state = "Alive"
    /\ c \in Children
    /\ child_state[c] = "Zombie"
    /\ child_state'        = [child_state EXCEPT ![c] = "Reaped"]
    /\ reaped_while_alive' = [reaped_while_alive EXCEPT ![c] = TRUE]
    /\ sigchld_pending'    = FALSE
    /\ IF \E i \in 1..Len(children) : children[i].pid = c THEN
         LET idx             == CHOOSE i \in 1..Len(children) : children[i].pid = c
             reaped_pgid     == children[idx].pgid
             new_children    == SwapRemove(children, idx)
             pgid_still_live == \E j \in 1..Len(new_children) : new_children[j].pgid = reaped_pgid
         IN
         /\ children'       = new_children
         /\ done_pipe_buf'  = [done_pipe_buf EXCEPT ![c] = "Status"]
         /\ leader_done_fd' = [leader_done_fd EXCEPT ![c] = "Closed"]
         /\ pty_fg_pgid'    = IF reaped_pgid = pty_fg_pgid /\ ~pgid_still_live
                              THEN FallbackFgPgid(new_children)
                              ELSE pty_fg_pgid
       ELSE
         UNCHANGED <<children, done_pipe_buf, leader_done_fd, pty_fg_pgid>>
    /\ UNCHANGED <<
           child_pgid, child_signaled,
           next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
           spawn_replied_ok,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
\* 6. Parent: wait_done_status(done_rx) & KillPgidOnDrop
\*    (src/shell/pty_leader.rs:278-283, src/shell/mod.rs:54-67, 130-148)

\* Normal completion: reads 4-byte wstatus -> Ok(ExitStatus), disarms KillPgidOnDrop.
ParentWaitGetsStatus(c) ==
    /\ c \in Children
    /\ parent_child[c] = "Waiting"
    /\ done_pipe_buf[c] = "Status"
    /\ parent_child' = [parent_child EXCEPT ![c] = "GotStatus"]
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, child_signaled, sigchld_pending,
           next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

\* Premature EOF: done_fd closed with 0 bytes -> Err(UnexpectedEof), early `?`
\* unwinds before guard.armed = false, so KillPgidOnDrop fires if armed.
ParentWaitGetsEof(c) ==
    /\ c \in Children
    /\ parent_child[c] = "Waiting"
    /\ leader_done_fd[c] = "Closed"
    /\ done_pipe_buf[c] = "Empty"
    /\ parent_child' = [parent_child EXCEPT ![c] = "GotEof"]
    /\ IF parent_kill_on_drop[c] /\ parent_child_pgid[c] > 0 THEN
         /\ parent_sent_sigkill' = [parent_sent_sigkill EXCEPT ![c] = TRUE]
         /\ child_signaled' = [p \in Children |->
                IF child_state[p] = "Running" /\ child_pgid[p] = parent_child_pgid[c]
                THEN TRUE ELSE child_signaled[p]]
       ELSE
         UNCHANGED <<parent_sent_sigkill, child_signaled>>
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, sigchld_pending,
           next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child_pgid, parent_kill_on_drop
       >>

\* Future dropped early before wait_done_status finishes -> KillPgidOnDrop::drop.
ParentDropChildFuture(c) ==
    /\ c \in Children
    /\ parent_child[c] = "Waiting"
    /\ parent_child' = [parent_child EXCEPT ![c] = "DroppedEarly"]
    /\ IF parent_kill_on_drop[c] /\ parent_child_pgid[c] > 0 THEN
         /\ parent_sent_sigkill' = [parent_sent_sigkill EXCEPT ![c] = TRUE]
         /\ child_signaled' = [p \in Children |->
                IF child_state[p] = "Running" /\ child_pgid[p] = parent_child_pgid[c]
                THEN TRUE ELSE child_signaled[p]]
       ELSE
         UNCHANGED <<parent_sent_sigkill, child_signaled>>
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, sigchld_pending,
           next_pid, sock_open, leader_state, rpc_state, in_flight_req, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child_pgid, parent_kill_on_drop
       >>

-----------------------------------------------------------------------------
\* 7. Teardown: Drop for PtySessionLeader -> Leader exits cleanly
\*    (src/shell/pty_leader.rs:255-275, 544-574)

\* Drop only runs when last Arc<Mutex<PtySessionLeader>> drops (no active spawn_child).
ParentDropLeader ==
    /\ sock_open
    /\ rpc_state = "Idle"
    /\ sock_open' = FALSE
    /\ UNCHANGED <<
           pty_fg_pgid, child_state, child_pgid, child_signaled, sigchld_pending,
           next_pid, leader_state, rpc_state, in_flight_req, in_flight_reply,
           children, leader_done_fd, done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

\* session_leader_main detects socket EOF (handle_spawn_request returns false),
\* runs teardown loop:
\*   for child in &children[..n_children] {
\*       if child.pgid > 0 && child.pgid != leader_pgid {
\*           libc::kill(-child.pgid, libc::SIGHUP);
\*       } else if child.pid > 0 {
\*           libc::kill(child.pid, libc::SIGHUP);
\*       }
\*       if child.done_fd >= 0 { libc::close(child.done_fd); }
\*   }
\*   libc::_exit(0);
\* Upon session leader _exit(0), the Unix kernel also delivers SIGHUP to the
\* PTY's foreground process group (pty_fg_pgid), if any live process belongs to it.
LeaderExitOnSockClose ==
    /\ leader_state = "Alive"
    /\ ~sock_open
    /\ LET tracked           == TrackedPids
           tracked_pgids     == { children[i].pgid : i \in 1..Len(children) } \ {LeaderPgid}
           tracked_leader_gp == { children[i].pid : i \in { j \in 1..Len(children) : children[j].pgid = LeaderPgid } }
       IN
       /\ leader_state'    = "Exited"
       /\ children'        = <<>>
       /\ sigchld_pending' = FALSE
       /\ pty_fg_pgid'     = LeaderPgid
       /\ leader_done_fd'  = [c \in Children |->
              IF c \in tracked THEN "Closed" ELSE leader_done_fd[c]]
       /\ child_signaled'  = [p \in Children |->
              IF child_state[p] = "Running"
                 /\ (child_pgid[p] \in tracked_pgids
                     \/ p \in tracked_leader_gp
                     \/ child_pgid[p] = pty_fg_pgid)
              THEN TRUE ELSE child_signaled[p]]
    /\ UNCHANGED <<
           child_state, child_pgid,
           next_pid, sock_open, rpc_state, in_flight_req, in_flight_reply,
           done_pipe_buf, spawn_replied_ok, reaped_while_alive,
           parent_child, parent_child_pgid, parent_kill_on_drop, parent_sent_sigkill
       >>

-----------------------------------------------------------------------------
Next ==
    \/ \E m \in PgModes, jpg \in OptPgid, kod \in BOOLEAN :
           ParentSendSpawnReq(m, jpg, kod)
    \/ \E ok \in BOOLEAN : LeaderHandleSpawnRequest(ok)
    \/ ParentRecvSpawnReply
    \/ \E c \in Children : ChildExit(c)
    \/ \E c \in Children : LeaderReapChild(c)
    \/ \E c \in Children : ParentWaitGetsStatus(c)
    \/ \E c \in Children : ParentWaitGetsEof(c)
    \/ \E c \in Children : ParentDropChildFuture(c)
    \/ ParentDropLeader
    \/ LeaderExitOnSockClose

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Safety Invariants

\* 1. Whenever the leader is alive and pty_fg_pgid is not leader_pgid, at least
\*    one live (unreaped) child process exists in that process group.
\*    (Harm: PtyControl::send_sigint at src/shell/pty.rs:106-120 reads TIOCGPGRP
\*    and gets a stale dead PGID -> kill(-pgid, SIGINT) returns ESRCH, and live
\*    /dev/tty readers receive SIGTTIN.)
ForegroundPgidAlwaysLive ==
    (leader_state = "Alive" /\ pty_fg_pgid # LeaderPgid) =>
        \E c \in Children :
            child_state[c] \in {"Running", "Zombie"} /\ child_pgid[c] = pty_fg_pgid

\* 2. Whenever the leader is alive, replied errno = 0 for a child, and that child
\*    has not yet been reaped, it is tracked in children with an open done_fd.
EverySpawnedChildTrackedUntilReaped ==
    leader_state = "Alive" =>
        \A c \in Children :
            (spawn_replied_ok[c] /\ child_state[c] \in {"Running", "Zombie"}) =>
                /\ \E i \in 1..Len(children) : children[i].pid = c
                /\ leader_done_fd[c] = "Open"

\* 3. Once the leader has exited and all spawned requests settled, zero done_fds
\*    remain open in the leader and every child either exited/reaped or received
\*    SIGHUP/SIGKILL.
NoDoneFdLeakAfterTeardown ==
    (leader_state = "Exited" /\ rpc_state = "Idle") =>
        /\ \A c \in Children : leader_done_fd[c] # "Open"
        /\ \A c \in Children :
               child_state[c] = "Running" => child_signaled[c]

\* 4. Whenever a child is reaped normally while the leader is alive, parent's
\*    done_rx receives a real 4-byte exit status (not premature EOF).
ReapedChildDeliversStatus ==
    \A c \in Children :
        reaped_while_alive[c] =>
            /\ done_pipe_buf[c] = "Status"
            /\ parent_child[c] # "GotEof"

\* 5. The leader never leaks an open done_fd outside its children table, and
\*    holds zero open done_fds after teardown.
NoLeaderDoneFdLeak ==
    /\ \A c \in Children :
           (leader_done_fd[c] = "Open") =>
               /\ leader_state = "Alive"
               /\ \E i \in 1..Len(children) : children[i].pid = c
    /\ (leader_state = "Exited") =>
           \A c \in Children : leader_done_fd[c] # "Open"

\* 6. Whenever execve fails (errno # 0), the grandchild is reaped synchronously,
\*    its done_fd is closed, and it never enters children.
ExecFailureNeverTrackedOrZombie ==
    \A c \in Children :
        (c < next_pid /\ ~spawn_replied_ok[c]) =>
            /\ child_state[c] = "Reaped"
            /\ leader_done_fd[c] = "Closed"
            /\ \A i \in 1..Len(children) : children[i].pid # c

\* 7. Once wait_done_status receives a 4-byte exit status, KillPgidOnDrop is
\*    disarmed and never sends SIGKILL to -pgid.
NoSpuriousKillAfterNormalExit ==
    \A c \in Children :
        (parent_child[c] = "GotStatus") => ~parent_sent_sigkill[c]

=============================================================================
