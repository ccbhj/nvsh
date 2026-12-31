--------------------------- MODULE SessionProtocol ---------------------------
(*
 * Formal TLA+ specification of nvsh's multi-session mode, focus, and lifecycle
 * coordination across three asynchronous actors:
 *   1. AppRuntime (src/app.rs: handle_key, handle_nvim_batch, handle_shell_event)
 *   2. ShellEngine & SessionManager (src/shell/mod.rs, src/session.rs)
 *   3. Embedded Neovim Lua bridge (lua/nvsh_bridge.lua)
 *
 * Synced to git commit: 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37
 *
 * Core promises checked:
 *   - PassthroughTargetsLiveRunningSession:
 *       Whenever the screen is in Passthrough Mode for session s, session s
 *       exists in SessionManager and is in Running State.
 *   - PassthroughMatchesActiveFocus:
 *       Whenever the screen is in Passthrough Mode for session s, the focused
 *       buffer (active_session_id) is that same session s.
 *   - EscapeStateCleanInNvimMode:
 *       Whenever AppMode is Nvim, PassthroughEscapeState is Idle.
 *   - ActiveSessionExists:
 *       Whenever active_session_id names a session s, session s exists in
 *       SessionManager (not destroyed).
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Sessions,       \* Finite set of SessionId values, e.g. {1, 2}
    MaxCmdId,       \* Max commands submitted per session, e.g. 2
    MaxQueueLen     \* Bound on each FIFO channel length, e.g. 2

ASSUME Sessions # {} /\ 0 \notin Sessions /\ MaxCmdId >= 1 /\ MaxQueueLen >= 1

OptSession == Sessions \cup {0}       \* 0 represents Rust Option::None / Lua vim.NIL
CmdIds     == 1..MaxCmdId
OptCmdId   == 0..MaxCmdId             \* 0 represents None

ModeNvim           == [kind |-> "Nvim", sid |-> 0]
ModePassthrough(s) == [kind |-> "Passthrough", sid |-> s]
ModeValues         == {ModeNvim} \cup {ModePassthrough(s) : s \in Sessions}

VARIABLES
    \* --- AppRuntime state (src/app.rs) ---
    mode,               \* AppMode: "Nvim" or <<"Passthrough", s>>
    escape_state,       \* PassthroughEscapeState: "Idle" | "PendingCtrlBackslash"
    active_session_id,  \* Option<SessionId>: 0 or s \in Sessions
    sessions,           \* [Sessions -> {"Absent", "Idle", "Running"}]
    running_cmd,        \* [Sessions -> OptCmdId] (SessionHandle.running_cmd_id)

    \* --- Neovim Lua bridge state (lua/nvsh_bridge.lua) ---
    created_ever,       \* Subset of Sessions ever allocated (buf handles never reuse)
    nvim_sessions,      \* Subset of Sessions currently alive in Lua `sessions[buf]`
    nvim_active,        \* OptSession (Lua `active_session_buf`)
    nvim_lifecycle,     \* [Sessions -> {"Idle", "Running"}] (`sess.lifecycle`)
    nvim_running_cmd,   \* [Sessions -> OptCmdId] (`sess.running_cmd_id`)
    nvim_next_cmd,      \* [Sessions -> 1..(MaxCmdId + 1)] (`sess.next_cmd_id`)

    \* --- Per-session ShellEngine state (src/shell/mod.rs) ---
    shell_alive,        \* [Sessions -> BOOLEAN]
    shell_exec,         \* [Sessions -> OptCmdId] (cmd currently in run_string)
    shell_pt_active,    \* [Sessions -> BOOLEAN] (OutputBridge passthrough_active)
    shell_queue,        \* [Sessions -> Seq(CmdIds)] (req_rx + pending Execute queue)

    \* --- Asynchronous FIFO channels ---
    nvim_to_app,        \* Seq(NvimIncoming)
    shell_to_app,       \* Seq(ShellEvent)
    app_to_nvim         \* Seq(AppToNvim)

vars == <<
    mode, escape_state, active_session_id, sessions, running_cmd,
    created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
    shell_alive, shell_exec, shell_pt_active, shell_queue,
    nvim_to_app, shell_to_app, app_to_nvim
>>

-----------------------------------------------------------------------------
\* Helpers

IsPassthrough(m) == m.kind = "Passthrough"
PtSid(m)         == m.sid

TypeOK ==
    /\ mode \in ModeValues
    /\ escape_state \in {"Idle", "PendingCtrlBackslash"}
    /\ active_session_id \in OptSession
    /\ sessions \in [Sessions -> {"Absent", "Idle", "Running"}]
    /\ running_cmd \in [Sessions -> OptCmdId]
    /\ created_ever \subseteq Sessions
    /\ nvim_sessions \subseteq created_ever
    /\ nvim_active \in OptSession
    /\ nvim_lifecycle \in [Sessions -> {"Idle", "Running"}]
    /\ nvim_running_cmd \in [Sessions -> OptCmdId]
    /\ nvim_next_cmd \in [Sessions -> 1..(MaxCmdId + 1)]
    /\ shell_alive \in [Sessions -> BOOLEAN]
    /\ shell_exec \in [Sessions -> OptCmdId]
    /\ shell_pt_active \in [Sessions -> BOOLEAN]
    /\ \A s \in Sessions : Len(shell_queue[s]) <= MaxQueueLen
    /\ Len(nvim_to_app) <= MaxQueueLen
    /\ Len(shell_to_app) <= MaxQueueLen
    /\ Len(app_to_nvim) <= MaxQueueLen

-----------------------------------------------------------------------------
\* Initial state: startup begins with empty workspace before initial SessionCreated.

Init ==
    /\ mode              = ModeNvim
    /\ escape_state      = "Idle"
    /\ active_session_id = 0
    /\ sessions          = [s \in Sessions |-> "Absent"]
    /\ running_cmd       = [s \in Sessions |-> 0]
    /\ created_ever      = {}
    /\ nvim_sessions     = {}
    /\ nvim_active       = 0
    /\ nvim_lifecycle    = [s \in Sessions |-> "Idle"]
    /\ nvim_running_cmd  = [s \in Sessions |-> 0]
    /\ nvim_next_cmd     = [s \in Sessions |-> 1]
    /\ shell_alive       = [s \in Sessions |-> FALSE]
    /\ shell_exec        = [s \in Sessions |-> 0]
    /\ shell_pt_active   = [s \in Sessions |-> FALSE]
    /\ shell_queue       = [s \in Sessions |-> <<>>]
    /\ nvim_to_app       = <<>>
    /\ shell_to_app      = <<>>
    /\ app_to_nvim       = <<>>

-----------------------------------------------------------------------------
\* 1. Neovim Lua Bridge Actions (lua/nvsh_bridge.lua)

\* create_session_buffer (lua/nvsh_bridge.lua:2546-2650)
\* Emits nvsh_session_created(s) then nvsh_active_session(s).
\* Note: To stay within MaxQueueLen we enqueue SessionCreated and ActiveSessionChanged
\* only when there is room for 2 messages.
NvimCreateSession(s) ==
    /\ s \in Sessions \ created_ever
    /\ Len(nvim_to_app) + 2 <= MaxQueueLen
    /\ created_ever'   = created_ever \cup {s}
    /\ nvim_sessions'  = nvim_sessions \cup {s}
    /\ nvim_active'    = s
    /\ nvim_lifecycle' = [nvim_lifecycle EXCEPT ![s] = "Idle"]
    /\ nvim_to_app'    = nvim_to_app \o <<[kind |-> "SessionCreated", sid |-> s],
                                          [kind |-> "ActiveSessionChanged", sid |-> s]>>
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* BufEnter autocmd (lua/nvsh_bridge.lua:3395-3418)
\* User or Lua autocmd switches focus to another Session Buffer or a File/History Buffer (0).
NvimSwitchFocus(target) ==
    /\ target \in (nvim_sessions \cup {0})
    /\ target # nvim_active
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ nvim_active' = target
    /\ nvim_to_app' = Append(nvim_to_app, [kind |-> "ActiveSessionChanged", sid |-> target])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* BufWipeout / BufDelete / :bwipeout! (lua/nvsh_bridge.lua:2188-2218, 2537-2543)
NvimDestroySession(s) ==
    /\ s \in nvim_sessions
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ nvim_sessions' = nvim_sessions \ {s}
    /\ nvim_active'   = IF nvim_active = s THEN 0 ELSE nvim_active
    /\ nvim_to_app'   = Append(nvim_to_app, [kind |-> "SessionDestroyed", sid |-> s])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* Insert <C-d> EOF on empty Active Prompt -> close_exited_session
\* (lua/nvsh_bridge.lua:2236-2253, 2928-2970)
\* Switches any window showing s to fallback session fb (emitting ActiveSessionChanged(fb))
\* when another live session exists, then calls cleanup_session(s) (emitting SessionDestroyed(s)).
NvimCtrlDEof(s) ==
    /\ s \in nvim_sessions
    /\ nvim_active = s
    /\ nvim_lifecycle[s] = "Idle"
    /\ LET others == nvim_sessions \ {s} IN
       IF others # {} THEN
         \E fb \in others :
           /\ Len(nvim_to_app) + 2 <= MaxQueueLen
           /\ nvim_sessions' = others
           /\ nvim_active'   = fb
           /\ nvim_to_app'   = nvim_to_app \o <<[kind |-> "ActiveSessionChanged", sid |-> fb],
                                                [kind |-> "SessionDestroyed", sid |-> s]>>
       ELSE
         /\ Len(nvim_to_app) < MaxQueueLen
         /\ nvim_sessions' = {}
         /\ nvim_active'   = 0
         /\ nvim_to_app'   = Append(nvim_to_app, [kind |-> "SessionDestroyed", sid |-> s])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* submit_text_as_new_block (lua/nvsh_bridge.lua:614-805)
\* Can trigger from active prompt OR History Buffer <CR> dispatch into target session.
NvimSubmitCommand(s) ==
    /\ s \in nvim_sessions
    /\ nvim_lifecycle[s] = "Idle"
    /\ nvim_next_cmd[s] <= MaxCmdId
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET cmd == nvim_next_cmd[s] IN
       /\ nvim_lifecycle'   = [nvim_lifecycle EXCEPT ![s] = "Running"]
       /\ nvim_running_cmd' = [nvim_running_cmd EXCEPT ![s] = cmd]
       /\ nvim_next_cmd'    = [nvim_next_cmd EXCEPT ![s] = cmd + 1]
       /\ nvim_to_app'      = Append(nvim_to_app, [kind |-> "SubmitCommand", sid |-> s, cmd |-> cmd])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* map_insert_entry in Running State (lua/nvsh_bridge.lua:2444-2485)
\* Pressing i/I/a/A in Normal Mode when sess.lifecycle == "running".
NvimRequestPassthrough(s) ==
    /\ s \in nvim_sessions
    /\ nvim_active = s
    /\ nvim_lifecycle[s] = "Running"
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ nvim_to_app' = Append(nvim_to_app, [kind |-> "RequestPassthrough", sid |-> s])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app, app_to_nvim>>

\* _G.nvsh_bridge.finish_command -> close_exited_session
\* (lua/nvsh_bridge.lua:3004-3070, 2928-2970)
NvimHandleFinishCommand ==
    /\ Len(app_to_nvim) > 0
    /\ LET msg == Head(app_to_nvim)
           s   == msg.sid
           cmd == msg.cmd
           ex  == msg.exited
       IN
       /\ app_to_nvim' = Tail(app_to_nvim)
       /\ IF s \in nvim_sessions THEN
            /\ IF nvim_running_cmd[s] = cmd THEN
                 /\ nvim_lifecycle'   = [nvim_lifecycle EXCEPT ![s] = "Idle"]
                 /\ nvim_running_cmd' = [nvim_running_cmd EXCEPT ![s] = 0]
               ELSE
                 UNCHANGED <<nvim_lifecycle, nvim_running_cmd>>
            /\ IF ex THEN
                 LET others == nvim_sessions \ {s} IN
                 IF nvim_active = s /\ others # {} THEN
                   \E fb \in others :
                     /\ Len(nvim_to_app) + 2 <= MaxQueueLen
                     /\ nvim_sessions' = others
                     /\ nvim_active'   = fb
                     /\ nvim_to_app'   = nvim_to_app \o <<[kind |-> "ActiveSessionChanged", sid |-> fb],
                                                          [kind |-> "SessionDestroyed", sid |-> s]>>
                 ELSE
                   /\ Len(nvim_to_app) < MaxQueueLen
                   /\ nvim_sessions' = others
                   /\ nvim_active'   = IF nvim_active = s THEN 0 ELSE nvim_active
                   /\ nvim_to_app'   = Append(nvim_to_app, [kind |-> "SessionDestroyed", sid |-> s])
               ELSE
                 /\ UNCHANGED <<nvim_sessions, nvim_active, nvim_to_app>>
          ELSE
            UNCHANGED <<nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_to_app>>
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   shell_to_app>>

-----------------------------------------------------------------------------
\* 2. AppRuntime::handle_nvim_batch (src/app.rs:257-414)

AppHandleNvimMsg ==
    /\ Len(nvim_to_app) > 0
    /\ LET msg == Head(nvim_to_app) IN
       /\ nvim_to_app' = Tail(nvim_to_app)
       /\ CASE msg.kind = "SessionCreated" ->
               LET s == msg.sid IN
               /\ IF sessions[s] = "Absent" THEN
                    /\ sessions'    = [sessions EXCEPT ![s] = "Idle"]
                    /\ shell_alive' = [shell_alive EXCEPT ![s] = TRUE]
                  ELSE
                    UNCHANGED <<sessions, shell_alive>>
               /\ active_session_id' = IF active_session_id = 0 THEN s ELSE active_session_id
               /\ UNCHANGED <<mode, escape_state, running_cmd, shell_exec, shell_pt_active, shell_queue>>
          [] msg.kind = "SessionDestroyed" ->
               LET s == msg.sid IN
               /\ IF mode = ModePassthrough(s) THEN
                    /\ mode'         = ModeNvim
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ active_session_id' = IF active_session_id = s THEN 0 ELSE active_session_id
               /\ sessions'          = [sessions EXCEPT ![s] = "Absent"]
               /\ running_cmd'       = [running_cmd EXCEPT ![s] = 0]
               /\ shell_alive'       = [shell_alive EXCEPT ![s] = FALSE]
               /\ shell_exec'        = [shell_exec EXCEPT ![s] = 0]
               /\ shell_pt_active'   = [shell_pt_active EXCEPT ![s] = FALSE]
               /\ shell_queue'       = [shell_queue EXCEPT ![s] = <<>>]
          [] msg.kind = "ActiveSessionChanged" ->
               \* Exact code in src/app.rs:288-299:
               \*   self.active_session_id =
               \*       session_id.filter(|id| self.sessions.get(*id).is_some());
               \*   if let AppMode::Passthrough(pt_sid) = self.mode
               \*       && self.active_session_id != Some(pt_sid)
               \*   { self.mode = AppMode::Nvim; self.escape_state = Idle; }
               LET next_active == IF msg.sid # 0 /\ sessions[msg.sid] # "Absent"
                                  THEN msg.sid ELSE 0
               IN
               /\ active_session_id' = next_active
               /\ IF IsPassthrough(mode) /\ next_active # PtSid(mode) THEN
                    /\ mode'         = ModeNvim
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ UNCHANGED <<sessions, running_cmd,
                              shell_alive, shell_exec, shell_pt_active, shell_queue>>
          [] msg.kind = "SubmitCommand" ->
               LET s == msg.sid
                   c == msg.cmd
               IN
               /\ Len(shell_queue[s]) < MaxQueueLen
               /\ IF sessions[s] = "Absent" THEN
                    /\ sessions'    = [sessions EXCEPT ![s] = "Running"]
                    /\ running_cmd' = [running_cmd EXCEPT ![s] = c]
                    /\ shell_alive' = [shell_alive EXCEPT ![s] = TRUE]
                    /\ shell_queue' = [shell_queue EXCEPT ![s] = Append(shell_queue[s], c)]
                  ELSE
                    /\ sessions'    = [sessions EXCEPT ![s] = "Running"]
                    /\ running_cmd' = [running_cmd EXCEPT ![s] = c]
                    /\ UNCHANGED shell_alive
                    /\ shell_queue' = IF shell_alive[s]
                                      THEN [shell_queue EXCEPT ![s] = Append(shell_queue[s], c)]
                                      ELSE shell_queue
               /\ UNCHANGED <<mode, escape_state, active_session_id, shell_exec, shell_pt_active>>
          [] msg.kind = "RequestPassthrough" ->
               \* Exact code in src/app.rs:366-376:
               \*   if self.active_session_id == Some(session_id)
               \*       && let Some(handle) = self.sessions.get(session_id)
               \*       && handle.lifecycle == SessionLifecycle::Running
               LET s == msg.sid IN
               /\ IF active_session_id = s /\ sessions[s] = "Running" THEN
                    /\ mode'         = ModePassthrough(s)
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ UNCHANGED <<active_session_id, sessions, running_cmd,
                              shell_alive, shell_exec, shell_pt_active, shell_queue>>
    /\ UNCHANGED <<created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_to_app, app_to_nvim>>

-----------------------------------------------------------------------------
\* 3. ShellEngine & PTY Reader Thread Actions (src/shell/mod.rs)

\* ShellEngine::run pops next Execute request from req_rx / pending.
ShellStartExec(s) ==
    /\ shell_alive[s]
    /\ shell_exec[s] = 0
    /\ Len(shell_queue[s]) > 0
    /\ shell_exec'      = [shell_exec EXCEPT ![s] = Head(shell_queue[s])]
    /\ shell_queue'     = [shell_queue EXCEPT ![s] = Tail(shell_queue[s])]
    /\ shell_pt_active' = [shell_pt_active EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, nvim_to_app, shell_to_app, app_to_nvim>>

\* OutputBridge::sync_passthrough detects DECSET 1049 or !ICANON -> EnterPassthrough.
ShellEmitEnterPassthrough(s) ==
    /\ shell_alive[s]
    /\ shell_exec[s] # 0
    /\ ~shell_pt_active[s]
    /\ Len(shell_to_app) < MaxQueueLen
    /\ shell_pt_active' = [shell_pt_active EXCEPT ![s] = TRUE]
    /\ shell_to_app'    = Append(shell_to_app, [kind |-> "EnterPassthrough", sid |-> s])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_queue, nvim_to_app, app_to_nvim>>

\* OutputBridge::sync_passthrough detects leave alt screen / raw mode -> LeavePassthrough.
ShellEmitLeavePassthrough(s) ==
    /\ shell_alive[s]
    /\ shell_exec[s] # 0
    /\ shell_pt_active[s]
    /\ Len(shell_to_app) < MaxQueueLen
    /\ shell_pt_active' = [shell_pt_active EXCEPT ![s] = FALSE]
    /\ shell_to_app'    = Append(shell_to_app, [kind |-> "LeavePassthrough", sid |-> s])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_queue, nvim_to_app, app_to_nvim>>

\* ShellEngine::execute_command finishes run_string, joins PTY reader, emits Finished.
ShellFinishExec(s, exited) ==
    /\ shell_alive[s]
    /\ shell_exec[s] # 0
    /\ exited \in BOOLEAN
    /\ LET need_leave == shell_pt_active[s]
           extra      == IF need_leave THEN 2 ELSE 1
           cmd        == shell_exec[s]
       IN
       /\ Len(shell_to_app) + extra <= MaxQueueLen
       /\ shell_exec'      = [shell_exec EXCEPT ![s] = 0]
       /\ shell_pt_active' = [shell_pt_active EXCEPT ![s] = FALSE]
       /\ shell_alive'     = IF exited THEN [shell_alive EXCEPT ![s] = FALSE] ELSE shell_alive
       /\ shell_queue'     = IF exited THEN [shell_queue EXCEPT ![s] = <<>>] ELSE shell_queue
       /\ shell_to_app'    = IF need_leave
                             THEN shell_to_app \o <<[kind |-> "LeavePassthrough", sid |-> s],
                                                    [kind |-> "Finished", sid |-> s, cmd |-> cmd, exited |-> exited]>>
                             ELSE Append(shell_to_app, [kind |-> "Finished", sid |-> s, cmd |-> cmd, exited |-> exited])
    /\ UNCHANGED <<mode, escape_state, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   nvim_to_app, app_to_nvim>>

-----------------------------------------------------------------------------
\* 4. AppRuntime::handle_shell_event (src/app.rs:417-524)

AppHandleShellEvent ==
    /\ Len(shell_to_app) > 0
    /\ LET ev == Head(shell_to_app)
           s  == ev.sid
       IN
       /\ shell_to_app' = Tail(shell_to_app)
       /\ CASE ev.kind = "EnterPassthrough" ->
               \* Exact code in src/app.rs:442-451:
               \*   if self.active_session_id == Some(session_id) {
               \*       self.mode = AppMode::Passthrough(session_id);
               \*       self.escape_state = PassthroughEscapeState::Idle;
               \*   }
               /\ IF active_session_id = s THEN
                    /\ mode'         = ModePassthrough(s)
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ UNCHANGED <<active_session_id, sessions, running_cmd,
                              shell_alive, shell_exec, shell_pt_active, shell_queue, app_to_nvim>>
          [] ev.kind = "LeavePassthrough" ->
               /\ IF mode = ModePassthrough(s) THEN
                    /\ mode'         = ModeNvim
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ UNCHANGED <<active_session_id, sessions, running_cmd,
                              shell_alive, shell_exec, shell_pt_active, shell_queue, app_to_nvim>>
          [] ev.kind = "Finished" ->
               LET cmd == ev.cmd
                   ex  == ev.exited
               IN
               /\ Len(app_to_nvim) < MaxQueueLen
               /\ IF ex THEN
                    /\ sessions'          = [sessions EXCEPT ![s] = "Absent"]
                    /\ running_cmd'       = [running_cmd EXCEPT ![s] = 0]
                    /\ active_session_id' = IF active_session_id = s THEN 0 ELSE active_session_id
                    /\ shell_alive'       = [shell_alive EXCEPT ![s] = FALSE]
                    /\ shell_exec'        = [shell_exec EXCEPT ![s] = 0]
                    /\ shell_pt_active'   = [shell_pt_active EXCEPT ![s] = FALSE]
                    /\ shell_queue'       = [shell_queue EXCEPT ![s] = <<>>]
                  ELSE
                    /\ IF sessions[s] # "Absent" /\ running_cmd[s] = cmd THEN
                         /\ sessions'    = [sessions EXCEPT ![s] = "Idle"]
                         /\ running_cmd' = [running_cmd EXCEPT ![s] = 0]
                       ELSE
                         UNCHANGED <<sessions, running_cmd>>
                    /\ UNCHANGED <<active_session_id, shell_alive, shell_exec, shell_pt_active, shell_queue>>
               /\ IF mode = ModePassthrough(s) THEN
                    /\ mode'         = ModeNvim
                    /\ escape_state' = "Idle"
                  ELSE
                    UNCHANGED <<mode, escape_state>>
               /\ app_to_nvim' = Append(app_to_nvim, [sid |-> s, cmd |-> cmd, exited |-> ex])
    /\ UNCHANGED <<created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   nvim_to_app>>

-----------------------------------------------------------------------------
\* 5. AppRuntime::handle_key in Passthrough Mode (src/app.rs:213-253)

KeyCtrlBackslash ==
    /\ IsPassthrough(mode)
    /\ escape_state = "Idle"
    /\ escape_state' = "PendingCtrlBackslash"
    /\ UNCHANGED <<mode, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   nvim_to_app, shell_to_app, app_to_nvim>>

KeyEscapeChordFinish ==
    /\ IsPassthrough(mode)
    /\ escape_state = "PendingCtrlBackslash"
    /\ mode'         = ModeNvim
    /\ escape_state' = "Idle"
    /\ UNCHANGED <<active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   nvim_to_app, shell_to_app, app_to_nvim>>

\* Also models `flush_expired_escape_chord()` timeout auto-flushing 0x1c to PTY (#25).
KeyOtherAfterCtrlBackslash ==
    /\ IsPassthrough(mode)
    /\ escape_state = "PendingCtrlBackslash"
    /\ escape_state' = "Idle"
    /\ UNCHANGED <<mode, active_session_id, sessions, running_cmd,
                   created_ever, nvim_sessions, nvim_active, nvim_lifecycle, nvim_running_cmd, nvim_next_cmd,
                   shell_alive, shell_exec, shell_pt_active, shell_queue,
                   nvim_to_app, shell_to_app, app_to_nvim>>

-----------------------------------------------------------------------------
Next ==
    \/ \E s \in Sessions : NvimCreateSession(s)
    \/ \E t \in OptSession : NvimSwitchFocus(t)
    \/ \E s \in Sessions : NvimDestroySession(s)
    \/ \E s \in Sessions : NvimCtrlDEof(s)
    \/ \E s \in Sessions : NvimSubmitCommand(s)
    \/ \E s \in Sessions : NvimRequestPassthrough(s)
    \/ NvimHandleFinishCommand
    \/ AppHandleNvimMsg
    \/ \E s \in Sessions : ShellStartExec(s)
    \/ \E s \in Sessions : ShellEmitEnterPassthrough(s)
    \/ \E s \in Sessions : ShellEmitLeavePassthrough(s)
    \/ \E s \in Sessions, ex \in BOOLEAN : ShellFinishExec(s, ex)
    \/ AppHandleShellEvent
    \/ KeyCtrlBackslash
    \/ KeyEscapeChordFinish
    \/ KeyOtherAfterCtrlBackslash

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Safety Invariants

\* 1. Whenever the screen is in Passthrough Mode for session s, session s exists
\*    in SessionManager and is in Running State.
PassthroughTargetsLiveRunningSession ==
    IsPassthrough(mode) => (sessions[PtSid(mode)] = "Running")

\* 2. Whenever the screen is in Passthrough Mode for session s, the user's focused
\*    buffer (active_session_id) is that same session s.
PassthroughMatchesActiveFocus ==
    IsPassthrough(mode) => (active_session_id = PtSid(mode))

\* 3. Whenever AppMode is Nvim, PassthroughEscapeState is Idle.
EscapeStateCleanInNvimMode ==
    (mode.kind = "Nvim") => (escape_state = "Idle")

\* 4. Whenever active_session_id names a session s, session s exists in SessionManager.
ActiveSessionExists ==
    (active_session_id # 0) => (sessions[active_session_id] # "Absent")

-----------------------------------------------------------------------------
\* Liveness / Fairness Specification
\*
\* Fairness is placed ONLY on system-progress actions (AppRuntime event loop,
\* Neovim finish_command consumer, and per-session ShellEngine execution tasks)
\* and NEVER on user/spontaneous input actions (NvimCreateSession,
\* NvimSwitchFocus, NvimDestroySession, NvimCtrlDEof, NvimSubmitCommand,
\* NvimRequestPassthrough, ShellEmitEnterPassthrough, KeyCtrlBackslash,
\* KeyEscapeChordFinish, KeyOtherAfterCtrlBackslash).
\*
\* Note on SF_vars(ShellFinishExec): in real Rust (src/shell/mod.rs),
\* `shell_event_tx` is an unbounded mpsc channel so finishing a command is
\* never blocked by queue capacity. In this bounded model (`MaxQueueLen = 2`),
\* finishing while `shell_pt_active[s] = TRUE` enqueues two events
\* (`LeavePassthrough` + `Finished`), so spontaneous `ShellEmitEnterPassthrough`
\* / `ShellEmitLeavePassthrough` toggles can repeatedly enable and disable
\* `ShellFinishExec` across the artificial `MaxQueueLen` gate. Strong fairness
\* on `ShellFinishExec` bridges only that finite-queue artifact.

LivenessSpec ==
    /\ Spec
    /\ WF_vars(AppHandleNvimMsg)
    /\ WF_vars(AppHandleShellEvent)
    /\ WF_vars(NvimHandleFinishCommand)
    /\ \A s \in Sessions : WF_vars(ShellStartExec(s))
    /\ \A s \in Sessions : WF_vars(ShellEmitLeavePassthrough(s))
    /\ \A s \in Sessions : SF_vars(\E ex \in BOOLEAN : ShellFinishExec(s, ex))

\* 1. Whenever a session enters Running in AppRuntime, it eventually settles
\*    back to Idle or Absent (no permanently stuck Running session).
SubmittedCommandEventuallySettles ==
    \A s \in Sessions : (sessions[s] = "Running") ~> (sessions[s] \in {"Idle", "Absent"})

\* 2. Whenever AppMode enters Passthrough, it eventually returns to Nvim mode
\*    (user is never permanently trapped in Passthrough after command completion).
PassthroughEventuallyExits ==
    (mode.kind = "Passthrough") ~> (mode.kind = "Nvim")

\* 3. Whenever shell_to_app has queued ShellEvents, it eventually drains to empty
\*    (finite command executions cannot leave unconsumed shell events stranded).
\*    Note: `nvim_to_app` does not unconditionally drain because a user may
\*    infinitely switch focus (`NvimSwitchFocus`) or request passthrough;
\*    `app_to_nvim` can be backpressure-starved under `MaxQueueLen = 2` when
\*    `exited = TRUE` requires 2 free slots in `nvim_to_app`.
ShellToAppEventuallyDrains ==
    (Len(shell_to_app) > 0) ~> (Len(shell_to_app) = 0)

=============================================================================
