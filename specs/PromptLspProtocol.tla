-------------------------- MODULE PromptLspProtocol --------------------------
(*
 * Formal TLA+ specification of nvsh's Active Prompt LSP async protocol across
 * three asynchronous actors:
 *   1. Embedded Neovim Lua bridge (lua/nvsh_bridge.lua):
 *        start_session_lsp (nvsh_lsp request/notify),
 *        request_prompt_diagnostics, request_lsp_on_type_format,
 *        clear_lsp_diagnostics, stop_session_lsp, submit_text_as_new_block,
 *        clear_session_buffer, cleanup_session,
 *        _G.nvsh_bridge.finish_command, _G.nvsh_bridge.lsp_response,
 *        _G.nvsh_bridge.insert_snapshot
 *   2. AppRuntime (src/app.rs):
 *        handle_nvim_batch (SubmitCommand, ClearBuffer, LspRequest, SessionDestroyed),
 *        handle_shell_event (Finished, LspResponse)
 *   3. ShellEngine (src/shell/mod.rs):
 *        run (ShellRequest::Execute, ShellRequest::Lsp in Idle),
 *        execute_command (ShellRequest::Lsp replying empty in Running, Finished)
 *
 * Synced to git commit: 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37
 *
 * Note on request-kind symmetry:
 *   `textDocument/completion` (lua/nvsh_bridge.lua:1994-2013) and
 *   `textDocument/hover` (lua/nvsh_bridge.lua:2014-2033) have identical
 *   protocol guards, pending-map lifecycle, AppRuntime/ShellEngine routing,
 *   and read-only response handling (neither mutates buffer lines nor
 *   published diagnostics). They are modeled together as method `"query"`
 *   to avoid redundant state-space symmetry.
 *
 * Core promises checked:
 *   - ReadOnlyHistoryNeverMutatedByLsp:
 *       No LSP TextEdit (format, rangeFormatting, or on_type_format) is ever
 *       applied to a read-only historical block (row < ps) or while the
 *       session is in Running state (or Destroyed).
 *   - NoStaleOnTypeEditApplied:
 *       No onTypeFormatting edit is ever applied to a different Active Prompt
 *       (ap_id changed) or after a newer changedtick or on_type_seq superseded it.
 *   - NoStaleFormatEditApplied:
 *       No textDocument/formatting (or rangeFormatting) edit is ever applied
 *       to a different Active Prompt (ap_id changed) or after a newer
 *       changedtick superseded the prompt snapshot it was computed for.
 *   - NoDiagnosticsPublishedWhileRunning:
 *       Whenever the session is in Running state (or Destroyed),
 *       published_diagnostics on the buffer is empty.
 *   - PendingCallbacksClearedOnTransition:
 *       Whenever the session transitions out of Idle (submit / destroy) or
 *       advances to a new Active Prompt (clear), no stale pending LSP request
 *       from the previous Active Prompt remains unresolved.
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    MaxPromptEpoch, \* Max Active Prompt epochs, e.g. 2
    MaxReqId,       \* Max LSP requests allocated per run, e.g. 3
    MaxQueueLen     \* Bound on each FIFO channel length, e.g. 2

ASSUME MaxPromptEpoch >= 2 /\ MaxReqId >= 2 /\ MaxQueueLen >= 1

MaxUserTick == 2                     \* Voluntary user edits/snapshots advance tick 1 -> 2
MaxTick     == MaxUserTick + MaxReqId \* apply_text_edits can further bump tick without saturating
MaxPs       == 2                     \* 0 = cleared, 1 = initial (row 0 read-only), 2 = shifted/next epoch

OptApId     == 0..MaxPromptEpoch     \* 0 represents Lua nil
OptCmdId    == 0..MaxPromptEpoch     \* 0 represents None / nil
ReqIds      == 1..MaxReqId
MaxDiagSeq  == MaxReqId + MaxPromptEpoch + 3

EmptyMap    == [x \in {} |-> 0]

RemoveKey(fn, k) ==
    [x \in (DOMAIN fn \ {k}) |-> fn[x]]

PutKey(fn, k, v) ==
    [x \in (DOMAIN fn \cup {k}) |-> IF x = k THEN v ELSE fn[x]]

MethodToRespKind(m) ==
    CASE m = "query"    -> "query"    \* represents complete / hover
      [] m = "diagnose" -> "diagnose"
      [] m = "format"   -> "edits"
      [] m = "on_type"  -> "edits"

VARIABLES
    \* --- Neovim Lua Session Buffer state (lua/nvsh_bridge.lua) ---
    nvim_lifecycle,     \* "Idle" | "Running" (`sess.lifecycle`)
    nvim_destroyed,     \* BOOLEAN (`sess.destroyed`)
    nvim_lsp_attached,  \* BOOLEAN (`sess.lsp.client_id ~= nil`)
    nvim_ap_id,         \* OptApId (`sess.active_prompt_id`, 0 = nil)
    nvim_next_ap_id,    \* 1..(MaxPromptEpoch + 1) (monotonic Active Prompt block id)
    nvim_running_cmd,   \* OptCmdId (`sess.running_cmd_id`)
    nvim_next_cmd,      \* 1..(MaxPromptEpoch + 1) (`sess.next_cmd_id`)
    buf_ps,             \* 0..MaxPs (start row of Active Prompt; rows 0..buf_ps-1 are read-only history)
    changedtick,        \* 1..MaxTick (`vim.api.nvim_buf_get_changedtick(buf)`)

    \* --- Lua in-process LSP client state (`sess.lsp`) ---
    lsp_next_req_id,    \* 1..(MaxReqId + 1) (`sess.lsp.next_req_id + 1`)
    diag_seq,           \* 0..MaxDiagSeq (`sess.lsp.diag_seq`)
    on_type_seq,        \* 0..MaxReqId (`sess.lsp.on_type_seq_by_row[ps+1]`)
    pending,            \* Partial map [sub(ReqIds) -> PendingEntry] (`sess.lsp.pending`)
    published_diags,    \* BOOLEAN (TRUE iff non-empty diagnostics published on buffer)

    \* --- AppRuntime state (src/app.rs) ---
    app_session,        \* "Idle" | "Running" | "Absent"
    app_running_cmd,    \* OptCmdId (`SessionHandle.running_cmd_id`)

    \* --- ShellEngine state (src/shell/mod.rs) ---
    shell_alive,        \* BOOLEAN
    shell_exec,         \* OptCmdId (0 = outer Idle loop, >0 = inside execute_command)
    shell_pending_exec, \* Seq(1..MaxPromptEpoch) (`pending` VecDeque in ShellEngine::execute_command)

    \* --- Asynchronous FIFO channels ---
    nvim_to_app,        \* Seq(NvimIncoming)
    shell_req_q,        \* Seq(ShellRequest)
    shell_to_app,       \* Seq(ShellEvent)
    app_to_nvim,        \* Seq(AppToNvim)

    \* --- Ghost audit flags (NEVER read by protocol guards; ONLY by invariants) ---
    violated_ro_history,    \* TRUE if a TextEdit ever applied to row < buf_ps or while Running/Destroyed
    violated_stale_on_type, \* TRUE if an onTypeFormatting edit applied across ap_id/seq/changedtick change
    violated_stale_format   \* TRUE if a formatting edit applied across ap_id/changedtick change

vars == <<
    nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
    nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
    buf_ps, changedtick,
    lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
    app_session, app_running_cmd,
    shell_alive, shell_exec, shell_pending_exec,
    nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
    violated_ro_history, violated_stale_on_type, violated_stale_format
>>

-----------------------------------------------------------------------------
TypeOK ==
    /\ nvim_lifecycle \in {"Idle", "Running"}
    /\ nvim_destroyed \in BOOLEAN
    /\ nvim_lsp_attached \in BOOLEAN
    /\ nvim_ap_id \in OptApId
    /\ nvim_next_ap_id \in 1..(MaxPromptEpoch + 1)
    /\ nvim_running_cmd \in OptCmdId
    /\ nvim_next_cmd \in 1..(MaxPromptEpoch + 1)
    /\ buf_ps \in 0..MaxPs
    /\ changedtick \in 1..MaxTick
    /\ lsp_next_req_id \in 1..(MaxReqId + 1)
    /\ diag_seq \in 0..MaxDiagSeq
    /\ on_type_seq \in 0..MaxReqId
    /\ DOMAIN pending \subseteq ReqIds
    /\ published_diags \in BOOLEAN
    /\ app_session \in {"Idle", "Running", "Absent"}
    /\ app_running_cmd \in OptCmdId
    /\ shell_alive \in BOOLEAN
    /\ shell_exec \in OptCmdId
    /\ Len(shell_pending_exec) <= MaxQueueLen
    /\ Len(nvim_to_app) <= MaxQueueLen
    /\ Len(shell_req_q) <= MaxQueueLen
    /\ Len(shell_to_app) <= MaxQueueLen
    /\ Len(app_to_nvim) <= MaxQueueLen
    /\ violated_ro_history \in BOOLEAN
    /\ violated_stale_on_type \in BOOLEAN
    /\ violated_stale_format \in BOOLEAN

-----------------------------------------------------------------------------
\* Initial state: Session is created, Idle, nvsh_lsp attached, with 1 frozen
\* historical row at row 0 and a 2-line Active Prompt (ap_id = 1) at rows 1..2.

Init ==
    /\ nvim_lifecycle         = "Idle"
    /\ nvim_destroyed         = FALSE
    /\ nvim_lsp_attached      = TRUE
    /\ nvim_ap_id             = 1
    /\ nvim_next_ap_id        = 2
    /\ nvim_running_cmd       = 0
    /\ nvim_next_cmd          = 1
    /\ buf_ps                 = 1
    /\ changedtick            = 1
    /\ lsp_next_req_id        = 1
    /\ diag_seq               = 0
    /\ on_type_seq            = 0
    /\ pending                = EmptyMap
    /\ published_diags        = FALSE
    /\ app_session            = "Idle"
    /\ app_running_cmd        = 0
    /\ shell_alive            = TRUE
    /\ shell_exec             = 0
    /\ shell_pending_exec     = <<>>
    /\ nvim_to_app            = <<>>
    /\ shell_req_q            = <<>>
    /\ shell_to_app           = <<>>
    /\ app_to_nvim            = <<>>
    /\ violated_ro_history    = FALSE
    /\ violated_stale_on_type = FALSE
    /\ violated_stale_format  = FALSE

-----------------------------------------------------------------------------
\* Helper representing clear_lsp_diagnostics(sess) (lua/nvsh_bridge.lua:1684-1705)
\* Increments diag_seq, resets on_type_seq_by_row, empties pending (resolving all
\* callbacks with empty results), and calls publish_lsp_diagnostics(sess, {}).

ClearLspDiagnostics ==
    /\ diag_seq'        = IF diag_seq < MaxDiagSeq THEN diag_seq + 1 ELSE diag_seq
    /\ on_type_seq'     = 0
    /\ pending'         = EmptyMap
    /\ published_diags' = FALSE

-----------------------------------------------------------------------------
\* 1. Neovim Lua Bridge: Outgoing LSP Requests (lua/nvsh_bridge.lua)

\* textDocument/completion (lua/nvsh_bridge.lua:1994-2013) &
\* textDocument/hover (lua/nvsh_bridge.lua:2014-2033)
\* Guard: get_active_prompt_slice(sess) requires ~destroyed, Idle, active_prompt_id ~= nil.
NvimSendQuery ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ lsp_next_req_id <= MaxReqId
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET rid == lsp_next_req_id IN
       /\ lsp_next_req_id' = rid + 1
       /\ pending' = PutKey(pending, rid, [
              kind  |-> "query",
              ap_id |-> nvim_ap_id,
              ps    |-> buf_ps
          ])
       /\ nvim_to_app' = Append(nvim_to_app, [
              kind     |-> "LspRequest",
              req_id   |-> rid,
              method   |-> "query",
              rel_line |-> 0
          ])
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   diag_seq, on_type_seq, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* request_prompt_diagnostics (lua/nvsh_bridge.lua:1889-1932)
NvimSendDiagnose ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ lsp_next_req_id <= MaxReqId
    /\ diag_seq < MaxDiagSeq
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET rid == lsp_next_req_id
           ds  == diag_seq + 1
       IN
       /\ lsp_next_req_id' = rid + 1
       /\ diag_seq'        = ds
       /\ pending' = PutKey(pending, rid, [
              kind     |-> "diagnose",
              ap_id    |-> nvim_ap_id,
              ps       |-> buf_ps,
              diag_seq |-> ds
          ])
       /\ nvim_to_app' = Append(nvim_to_app, [
              kind     |-> "LspRequest",
              req_id   |-> rid,
              method   |-> "diagnose",
              rel_line |-> 0
          ])
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   on_type_seq, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* textDocument/formatting & textDocument/rangeFormatting (lua/nvsh_bridge.lua)
\* Stores { kind="edits", ap_id, ps, req_tick, callback } where req_tick is
\* vim.api.nvim_buf_get_changedtick(buf) at dispatch time.
NvimSendFormat ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ lsp_next_req_id <= MaxReqId
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET rid == lsp_next_req_id IN
       /\ lsp_next_req_id' = rid + 1
       /\ pending' = PutKey(pending, rid, [
              kind     |-> "format",
              ap_id    |-> nvim_ap_id,
              ps       |-> buf_ps,
              req_tick |-> changedtick
          ])
       /\ nvim_to_app' = Append(nvim_to_app, [
              kind     |-> "LspRequest",
              req_id   |-> rid,
              method   |-> "format",
              rel_line |-> 0
          ])
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   diag_seq, on_type_seq, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* request_lsp_on_type_format -> textDocument/onTypeFormatting
\* (lua/nvsh_bridge.lua:1729-1761, 2086-2111)
\* Targets continuation line row0 = buf_ps + 1 (rel_line = 1).
NvimSendOnTypeFormat ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ lsp_next_req_id <= MaxReqId
    /\ on_type_seq < MaxReqId
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET rid  == lsp_next_req_id
           sq   == on_type_seq + 1
           row0 == buf_ps + 1
       IN
       /\ lsp_next_req_id' = rid + 1
       /\ on_type_seq'     = sq
       /\ pending' = PutKey(pending, rid, [
              kind     |-> "on_type",
              ap_id    |-> nvim_ap_id,
              ps       |-> buf_ps,
              row0     |-> row0,
              req_tick |-> changedtick,
              req_seq  |-> sq
          ])
       /\ nvim_to_app' = Append(nvim_to_app, [
              kind     |-> "LspRequest",
              req_id   |-> rid,
              method   |-> "on_type",
              rel_line |-> 1
          ])
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   diag_seq, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* $/cancelRequest (lua/nvsh_bridge.lua:2119-2123)
NvimCancelRequest(id) ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ id \in DOMAIN pending
    /\ pending' = RemoveKey(pending, id)
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

-----------------------------------------------------------------------------
\* 2. Neovim Lua Bridge: User Edits & Session Lifecycle Transitions

\* User edits Active Prompt (bumps changedtick).
NvimEditPrompt ==
    /\ ~nvim_destroyed
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ changedtick < MaxUserTick
    /\ changedtick' = changedtick + 1
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* _G.nvsh_bridge.insert_snapshot while Idle (lua/nvsh_bridge.lua)
\* Inserts a read-only snapshot block above the Active Prompt, shifting buf_ps upward.
NvimInsertSnapshot ==
    /\ ~nvim_destroyed
    /\ nvim_lifecycle = "Idle"
    /\ nvim_ap_id # 0
    /\ buf_ps < MaxPs
    /\ changedtick < MaxUserTick
    /\ buf_ps'      = buf_ps + 1
    /\ changedtick' = changedtick + 1
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* submit_text_as_new_block (lua/nvsh/prompt.lua)
\* Triggered from Active Prompt <CR>, Normal <CR> on historical command, :NvshPipe,
\* or History Buffer <CR>; guarded on sess.lifecycle == "idle" (#9).
\* Sets lifecycle="running", active_prompt_id=nil, calls clear_lsp_diagnostics(sess),
\* and notifies nvsh_submit.
NvimSubmitCommand ==
    /\ ~nvim_destroyed
    /\ nvim_lifecycle = "Idle"
    /\ nvim_next_cmd <= MaxPromptEpoch
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ LET cmd == nvim_next_cmd IN
       /\ nvim_lifecycle'   = "Running"
       /\ nvim_running_cmd' = cmd
       /\ nvim_next_cmd'    = cmd + 1
       /\ nvim_ap_id'       = 0
       /\ ClearLspDiagnostics
       /\ nvim_to_app'      = Append(nvim_to_app, [kind |-> "SubmitCommand", cmd |-> cmd])
    /\ UNCHANGED <<nvim_destroyed, nvim_lsp_attached, nvim_next_ap_id,
                   buf_ps, changedtick, lsp_next_req_id,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* stop_session_lsp via _G.nvsh.setup({ lsp = { enabled = false } })
\* (lua/nvsh_bridge.lua:1934-1953)
NvimStopLsp ==
    /\ ~nvim_destroyed
    /\ nvim_lsp_attached
    /\ ClearLspDiagnostics
    /\ nvim_lsp_attached' = FALSE
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick, lsp_next_req_id,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* clear_session_buffer / :NvshClear (lua/nvsh/nav.lua)
\* Guarded on sess.lifecycle == "idle" (#10). Calls clear_lsp_diagnostics(sess),
\* resets buffer & lifecycle="idle", opens new ap_id.
\* (Also covers Idle-to-new-prompt transitions such as blank Enter at line 851-876.)
NvimClearBuffer ==
    /\ ~nvim_destroyed
    /\ nvim_lifecycle = "Idle"
    /\ nvim_next_ap_id <= MaxPromptEpoch
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ ClearLspDiagnostics
    /\ nvim_lifecycle'   = "Idle"
    /\ nvim_running_cmd' = 0
    /\ nvim_ap_id'       = nvim_next_ap_id
    /\ nvim_next_ap_id'  = nvim_next_ap_id + 1
    /\ buf_ps'           = 0
    /\ nvim_to_app'      = Append(nvim_to_app, [kind |-> "ClearBuffer"])
    /\ UNCHANGED <<nvim_destroyed, nvim_lsp_attached, nvim_next_cmd,
                   changedtick, lsp_next_req_id,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* cleanup_session via BufWipeout / BufDelete (lua/nvsh_bridge.lua:2188-2210)
\* Calls stop_session_lsp(sess) -> clear_lsp_diagnostics(sess), sets destroyed=true.
NvimDestroySession ==
    /\ ~nvim_destroyed
    /\ Len(nvim_to_app) < MaxQueueLen
    /\ ClearLspDiagnostics
    /\ nvim_lsp_attached' = FALSE
    /\ nvim_destroyed'    = TRUE
    /\ nvim_ap_id'        = 0
    /\ nvim_to_app'       = Append(nvim_to_app, [kind |-> "SessionDestroyed"])
    /\ UNCHANGED <<nvim_lifecycle, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick, lsp_next_req_id,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

-----------------------------------------------------------------------------
\* 3. Neovim Lua Bridge: Incoming Rust RPC Notifications (app_to_nvim)

\* _G.nvsh_bridge.finish_command (lua/nvsh_bridge.lua:3004-3071)
NvimHandleFinishCommand ==
    /\ Len(app_to_nvim) > 0
    /\ Head(app_to_nvim).kind = "FinishCommand"
    /\ LET msg == Head(app_to_nvim) IN
       /\ app_to_nvim' = Tail(app_to_nvim)
       /\ IF nvim_destroyed THEN
            UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                        nvim_ap_id, nvim_next_ap_id, nvim_running_cmd,
                        buf_ps, diag_seq, on_type_seq, pending, published_diags,
                        nvim_to_app>>
          ELSE IF msg.exited THEN
            \* close_exited_session -> cleanup_session -> stop_session_lsp
            /\ Len(nvim_to_app) < MaxQueueLen
            /\ ClearLspDiagnostics
            /\ nvim_lifecycle'    = IF nvim_running_cmd = msg.cmd THEN "Idle" ELSE nvim_lifecycle
            /\ nvim_running_cmd'  = IF nvim_running_cmd = msg.cmd THEN 0 ELSE nvim_running_cmd
            /\ nvim_lsp_attached' = FALSE
            /\ nvim_destroyed'    = TRUE
            /\ nvim_ap_id'        = 0
            /\ nvim_to_app'       = Append(nvim_to_app, [kind |-> "SessionDestroyed"])
            /\ UNCHANGED <<nvim_next_ap_id, buf_ps>>
          ELSE
            /\ nvim_lifecycle'   = IF nvim_running_cmd = msg.cmd THEN "Idle" ELSE nvim_lifecycle
            /\ nvim_running_cmd' = IF nvim_running_cmd = msg.cmd THEN 0 ELSE nvim_running_cmd
            /\ IF nvim_ap_id = 0 /\ nvim_next_ap_id <= MaxPromptEpoch THEN
                 /\ nvim_ap_id'      = nvim_next_ap_id
                 /\ nvim_next_ap_id' = nvim_next_ap_id + 1
                 /\ buf_ps'          = IF buf_ps < MaxPs THEN buf_ps + 1 ELSE buf_ps
               ELSE
                 UNCHANGED <<nvim_ap_id, nvim_next_ap_id, buf_ps>>
            /\ UNCHANGED <<nvim_destroyed, nvim_lsp_attached,
                           diag_seq, on_type_seq, pending, published_diags,
                           nvim_to_app>>
    /\ UNCHANGED <<nvim_next_cmd, changedtick, lsp_next_req_id,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   shell_req_q, shell_to_app,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* _G.nvsh_bridge.lsp_response (lua/nvsh_bridge.lua:3146-3277)
\* Plus callback execution for textDocument/formatting (Neovim default handler)
\* and textDocument/onTypeFormatting (request_lsp_on_type_format:1761-1848).
NvimHandleLspResponse ==
    /\ Len(app_to_nvim) > 0
    /\ Head(app_to_nvim).kind = "LspResponse"
    /\ LET msg == Head(app_to_nvim)
           rid == msg.req_id
       IN
       /\ app_to_nvim' = Tail(app_to_nvim)
       /\ IF nvim_destroyed \/ rid \notin DOMAIN pending THEN
            UNCHANGED <<changedtick, pending, published_diags,
                        violated_ro_history, violated_stale_on_type, violated_stale_format>>
          ELSE
            LET entry == pending[rid] IN
            /\ pending' = RemoveKey(pending, rid)
            /\ CASE msg.kind_str = "query" ->
                     UNCHANGED <<changedtick, published_diags,
                                 violated_ro_history, violated_stale_on_type, violated_stale_format>>
                 [] msg.kind_str = "diagnose" ->
                     \* lua/nvsh_bridge.lua:3227-3256
                     /\ IF entry.diag_seq # diag_seq
                           \/ nvim_lifecycle # "Idle"
                           \/ nvim_ap_id # entry.ap_id
                        THEN UNCHANGED published_diags
                        ELSE published_diags' = msg.has_payload
                     /\ UNCHANGED <<changedtick,
                                    violated_ro_history, violated_stale_on_type, violated_stale_format>>
                 [] msg.kind_str = "edits" ->
                     \* lua/nvsh_bridge.lua (_G.nvsh_bridge.lsp_response):
                     \* Guards lifecycle == "idle", active_prompt_id == entry.ap_id,
                     \* and vim.api.nvim_buf_get_changedtick(sess.buf) == entry.req_tick.
                     LET has_edits == (nvim_lifecycle = "Idle"
                                       /\ nvim_ap_id = entry.ap_id
                                       /\ changedtick = entry.req_tick
                                       /\ msg.has_payload)
                         cur_ps    == IF nvim_ap_id # 0 THEN buf_ps ELSE entry.ps
                         cur_pe    == cur_ps + 1
                         edit_row  == cur_ps + msg.rel_line
                     IN
                     IF entry.kind = "format" THEN
                       \* Neovim textDocument/formatting & rangeFormatting handler applies
                       \* lsp_edits iff lsp_response passed lifecycle, ap_id, and req_tick checks.
                       IF has_edits THEN
                         /\ violated_ro_history' = (violated_ro_history
                                \/ nvim_lifecycle # "Idle"
                                \/ nvim_destroyed
                                \/ edit_row < buf_ps)
                         /\ violated_stale_format' = (violated_stale_format
                                \/ entry.ap_id # nvim_ap_id
                                \/ entry.req_tick # changedtick)
                         /\ changedtick' = IF changedtick < MaxTick THEN changedtick + 1 ELSE changedtick
                         /\ UNCHANGED <<published_diags, violated_stale_on_type>>
                       ELSE
                         UNCHANGED <<changedtick, published_diags,
                                     violated_ro_history, violated_stale_on_type, violated_stale_format>>
                     ELSE
                       \* entry.kind = "on_type" -> request_lsp_on_type_format callback:
                       \*   1. #res > 0 (has_edits, already tick-checked in lsp_response)
                       \*   2. ~destroyed /\ lifecycle == "idle" /\ ap_id == expected_ap_id
                       \*      /\ on_type_seq_by_row[row0] == req_seq
                       \*   3. row0 in [cur_ps, cur_pe] /\ edit_row in [cur_ps, cur_pe]
                       \*   4. cur_tick == req_tick (strict, no elseif fallback)
                       LET on_type_applies ==
                             /\ has_edits
                             /\ ~nvim_destroyed
                             /\ nvim_lifecycle = "Idle"
                             /\ nvim_ap_id = entry.ap_id
                             /\ on_type_seq = entry.req_seq
                             /\ entry.row0 >= cur_ps /\ entry.row0 <= cur_pe
                             /\ edit_row >= cur_ps /\ edit_row <= cur_pe
                             /\ changedtick = entry.req_tick
                       IN
                       IF on_type_applies THEN
                         /\ violated_ro_history' = (violated_ro_history
                                \/ nvim_lifecycle # "Idle"
                                \/ nvim_destroyed
                                \/ edit_row < buf_ps)
                         /\ violated_stale_on_type' = (violated_stale_on_type
                                \/ entry.ap_id # nvim_ap_id
                                \/ entry.req_seq # on_type_seq
                                \/ entry.req_tick # changedtick)
                         /\ changedtick' = IF changedtick < MaxTick THEN changedtick + 1 ELSE changedtick
                         /\ UNCHANGED <<published_diags, violated_stale_format>>
                       ELSE
                         UNCHANGED <<changedtick, published_diags,
                                     violated_ro_history, violated_stale_on_type, violated_stale_format>>
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, lsp_next_req_id, diag_seq, on_type_seq,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, shell_pending_exec,
                   nvim_to_app, shell_req_q, shell_to_app>>

-----------------------------------------------------------------------------
\* 4. AppRuntime::handle_nvim_batch (src/app.rs:257-414)

AppHandleNvimMsg ==
    /\ Len(nvim_to_app) > 0
    /\ LET msg == Head(nvim_to_app) IN
       /\ nvim_to_app' = Tail(nvim_to_app)
       /\ CASE msg.kind = "SubmitCommand" ->
               \* src/app.rs:344-365
               /\ Len(shell_req_q) < MaxQueueLen
               /\ app_session'     = "Running"
               /\ app_running_cmd' = msg.cmd
               /\ IF app_session = "Absent" THEN
                    /\ shell_alive' = TRUE
                    /\ shell_req_q' = Append(shell_req_q, [kind |-> "Execute", cmd |-> msg.cmd])
                  ELSE
                    /\ UNCHANGED shell_alive
                    /\ shell_req_q' = IF shell_alive
                                      THEN Append(shell_req_q, [kind |-> "Execute", cmd |-> msg.cmd])
                                      ELSE shell_req_q
               /\ UNCHANGED <<shell_exec, shell_pending_exec, app_to_nvim>>
          [] msg.kind = "ClearBuffer" ->
               \* src/app.rs:383: NvimIncoming::ClearBuffer { .. } => {}
               UNCHANGED <<app_session, app_running_cmd,
                           shell_alive, shell_exec, shell_pending_exec,
                           shell_req_q, app_to_nvim>>
          [] msg.kind = "SessionDestroyed" ->
               \* src/app.rs:274-286
               /\ app_session'        = "Absent"
               /\ app_running_cmd'    = 0
               /\ shell_alive'        = FALSE
               /\ shell_exec'         = 0
               /\ shell_pending_exec' = <<>>
               /\ shell_req_q'        = <<>>
               /\ UNCHANGED app_to_nvim
          [] msg.kind = "LspRequest" ->
               \* src/app.rs:384-405
               \* Forward iff session exists and lifecycle == Idle and req_tx open;
               \* otherwise immediately reply empty via nvim.send_lsp_response.
               IF app_session = "Idle" /\ shell_alive THEN
                 /\ Len(shell_req_q) < MaxQueueLen
                 /\ shell_req_q' = Append(shell_req_q, [
                        kind     |-> "Lsp",
                        req_id   |-> msg.req_id,
                        method   |-> msg.method,
                        rel_line |-> msg.rel_line
                    ])
                 /\ UNCHANGED <<app_session, app_running_cmd,
                                shell_alive, shell_exec, shell_pending_exec, app_to_nvim>>
               ELSE
                 /\ Len(app_to_nvim) < MaxQueueLen
                 /\ app_to_nvim' = Append(app_to_nvim, [
                        kind        |-> "LspResponse",
                        req_id      |-> msg.req_id,
                        kind_str    |-> MethodToRespKind(msg.method),
                        has_payload |-> FALSE,
                        rel_line    |-> msg.rel_line
                    ])
                 /\ UNCHANGED <<app_session, app_running_cmd,
                                shell_alive, shell_exec, shell_pending_exec, shell_req_q>>
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   shell_to_app,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

-----------------------------------------------------------------------------
\* 5. ShellEngine Actions (src/shell/mod.rs:316-340, 520-655)

\* Outer Idle loop pops pending Execute first (src/shell/mod.rs:308-315)
ShellStartPendingExec ==
    /\ shell_alive
    /\ shell_exec = 0
    /\ Len(shell_pending_exec) > 0
    /\ shell_exec'         = Head(shell_pending_exec)
    /\ shell_pending_exec' = Tail(shell_pending_exec)
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, nvim_to_app, shell_req_q, shell_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* Outer Idle loop pops req_rx when pending is empty (src/shell/mod.rs:316-339)
ShellPopIdleReq ==
    /\ shell_alive
    /\ shell_exec = 0
    /\ Len(shell_pending_exec) = 0
    /\ Len(shell_req_q) > 0
    /\ LET req == Head(shell_req_q) IN
       /\ shell_req_q' = Tail(shell_req_q)
       /\ IF req.kind = "Execute" THEN
            /\ shell_exec' = req.cmd
            /\ UNCHANGED shell_to_app
          ELSE
            \* ShellRequest::Lsp in Idle -> handle_lsp_request produces non-empty response
            /\ Len(shell_to_app) < MaxQueueLen
            /\ shell_to_app' = Append(shell_to_app, [
                   kind        |-> "LspResponse",
                   req_id      |-> req.req_id,
                   kind_str    |-> MethodToRespKind(req.method),
                   has_payload |-> TRUE,
                   rel_line    |-> req.rel_line
               ])
            /\ UNCHANGED shell_exec
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_pending_exec, nvim_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* Running loop select! pops req_rx (src/shell/mod.rs:522-545)
\* Execute is queued into `pending`; Lsp immediately replies empty!
ShellPopRunningReq ==
    /\ shell_alive
    /\ shell_exec # 0
    /\ Len(shell_req_q) > 0
    /\ LET req == Head(shell_req_q) IN
       /\ shell_req_q' = Tail(shell_req_q)
       /\ IF req.kind = "Execute" THEN
            /\ Len(shell_pending_exec) < MaxQueueLen
            /\ shell_pending_exec' = Append(shell_pending_exec, req.cmd)
            /\ UNCHANGED shell_to_app
          ELSE
            \* src/shell/mod.rs:538-544: ShellRequest::Lsp while Running -> empty_response
            /\ Len(shell_to_app) < MaxQueueLen
            /\ shell_to_app' = Append(shell_to_app, [
                   kind        |-> "LspResponse",
                   req_id      |-> req.req_id,
                   kind_str    |-> MethodToRespKind(req.method),
                   has_payload |-> FALSE,
                   rel_line    |-> req.rel_line
               ])
            /\ UNCHANGED shell_pending_exec
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   shell_alive, shell_exec, nvim_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

\* ShellEngine::execute_command finishes run_string and emits ShellEvent::Finished
\* (src/shell/mod.rs:640-655)
ShellFinishExec(exited) ==
    /\ shell_alive
    /\ shell_exec # 0
    /\ exited \in BOOLEAN
    /\ Len(shell_to_app) < MaxQueueLen
    /\ LET cmd == shell_exec IN
       /\ shell_exec'         = 0
       /\ shell_alive'        = IF exited THEN FALSE ELSE TRUE
       /\ shell_req_q'        = IF exited THEN <<>> ELSE shell_req_q
       /\ shell_pending_exec' = IF exited THEN <<>> ELSE shell_pending_exec
       /\ shell_to_app'       = Append(shell_to_app, [
              kind   |-> "Finished",
              cmd    |-> cmd,
              exited |-> exited
          ])
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   app_session, app_running_cmd,
                   nvim_to_app, app_to_nvim,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

-----------------------------------------------------------------------------
\* 6. AppRuntime::handle_shell_event (src/app.rs:476-524)

AppHandleShellEvent ==
    /\ Len(shell_to_app) > 0
    /\ Len(app_to_nvim) < MaxQueueLen
    /\ LET ev == Head(shell_to_app) IN
       /\ shell_to_app' = Tail(shell_to_app)
       /\ CASE ev.kind = "LspResponse" ->
               \* src/app.rs:512-523
               /\ app_to_nvim' = Append(app_to_nvim, [
                      kind        |-> "LspResponse",
                      req_id      |-> ev.req_id,
                      kind_str    |-> ev.kind_str,
                      has_payload |-> ev.has_payload,
                      rel_line    |-> ev.rel_line
                  ])
               /\ UNCHANGED <<app_session, app_running_cmd,
                              shell_alive, shell_exec, shell_pending_exec, shell_req_q>>
          [] ev.kind = "Finished" ->
               \* src/app.rs:476-511
               /\ app_to_nvim' = Append(app_to_nvim, [
                      kind   |-> "FinishCommand",
                      cmd    |-> ev.cmd,
                      exited |-> ev.exited
                  ])
               /\ IF ev.exited THEN
                    /\ app_session'        = "Absent"
                    /\ app_running_cmd'    = 0
                    /\ shell_alive'        = FALSE
                    /\ shell_exec'         = 0
                    /\ shell_pending_exec' = <<>>
                    /\ shell_req_q'        = <<>>
                  ELSE
                    /\ IF app_session # "Absent" /\ app_running_cmd = ev.cmd THEN
                         /\ app_session'     = "Idle"
                         /\ app_running_cmd' = 0
                       ELSE
                         UNCHANGED <<app_session, app_running_cmd>>
                    /\ UNCHANGED <<shell_alive, shell_exec, shell_pending_exec, shell_req_q>>
    /\ UNCHANGED <<nvim_lifecycle, nvim_destroyed, nvim_lsp_attached,
                   nvim_ap_id, nvim_next_ap_id, nvim_running_cmd, nvim_next_cmd,
                   buf_ps, changedtick,
                   lsp_next_req_id, diag_seq, on_type_seq, pending, published_diags,
                   nvim_to_app,
                   violated_ro_history, violated_stale_on_type, violated_stale_format>>

-----------------------------------------------------------------------------
Next ==
    \/ NvimSendQuery
    \/ NvimSendDiagnose
    \/ NvimSendFormat
    \/ NvimSendOnTypeFormat
    \/ \E id \in ReqIds : NvimCancelRequest(id)
    \/ NvimEditPrompt
    \/ NvimInsertSnapshot
    \/ NvimSubmitCommand
    \/ NvimStopLsp
    \/ NvimClearBuffer
    \/ NvimDestroySession
    \/ NvimHandleFinishCommand
    \/ NvimHandleLspResponse
    \/ AppHandleNvimMsg
    \/ ShellStartPendingExec
    \/ ShellPopIdleReq
    \/ ShellPopRunningReq
    \/ \E ex \in BOOLEAN : ShellFinishExec(ex)
    \/ AppHandleShellEvent

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Safety Invariants

\* 1. No LSP TextEdit (format or on_type_format) is ever applied to a read-only
\*    historical block (row < ps) or while the session is Running (or Destroyed).
ReadOnlyHistoryNeverMutatedByLsp ==
    ~violated_ro_history

\* 2. No onTypeFormatting edit is ever applied to a different Active Prompt
\*    (ap_id changed) or after a newer changedtick or on_type_seq superseded it.
NoStaleOnTypeEditApplied ==
    ~violated_stale_on_type

\* 3. No textDocument/formatting (or rangeFormatting) edit is ever applied to
\*    a different Active Prompt or after a newer changedtick superseded it.
NoStaleFormatEditApplied ==
    ~violated_stale_format

\* 4. Whenever the session is in Running state (or Destroyed), published_diagnostics
\*    on the buffer is empty (no stale squiggles left on frozen Executions).
NoDiagnosticsPublishedWhileRunning ==
    (nvim_lifecycle = "Running" \/ app_session = "Running" \/ nvim_destroyed) => ~published_diags

\* 5. Whenever the session transitions out of Idle (submit / destroy) or advances
\*    to a new Active Prompt (clear), no stale pending LSP request from the
\*    previous Active Prompt remains unresolved in pending.
PendingCallbacksClearedOnTransition ==
    /\ (nvim_lifecycle = "Running" \/ nvim_destroyed) => (DOMAIN pending = {})
    /\ (nvim_lifecycle = "Idle" /\ ~nvim_destroyed) =>
           \A id \in DOMAIN pending : pending[id].ap_id = nvim_ap_id

=============================================================================
