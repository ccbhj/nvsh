---------------------------- MODULE BufferBlocks ----------------------------
(*
 * Formal TLA+ specification of nvsh's Session Buffer block layout, Active Prompt
 * boundary recovery, and Background Job (`cmd &`) output isolation.
 *
 * Covers lua/nvsh_bridge.lua (synced to git commit 0fe201549bfd11fe67a3f074fa7f70ca12ef5a37):
 *   - get_block_range, set_block_marks, sync_active_prompt_end, in_readonly_zone
 *   - create_prompt_at_bottom, remove_block_at, submit_text_as_new_block
 *   - handle_enter_in_prompt (blank prompt & foreground submit), handle_normal_enter
 *   - insert_newline_in_prompt, clear_session_buffer (:NvshClear)
 *   - Normal `dd` keymap & Visual delete + TextChanged sync_active_prompt_end recovery
 *   - _G.nvsh_bridge.append_output (foreground + isolated `cmd &` background jobs)
 *   - _G.nvsh_bridge.mark_backgrounded, _G.nvsh_bridge.finish_command
 *   - _G.nvsh_bridge.insert_snapshot
 *   - _G.nvsh_bridge.insert_rc_output
 *
 * Core promises checked:
 *   - BlocksStrictlyPartitionBuffer:
 *       Every block covers a non-empty valid row range [start, end], blocks are
 *       strictly contiguous (blocks[i].end + 1 = blocks[i+1].start), the first
 *       block starts at 0, and the last block ends at buffer_line_count - 1.
 *   - ActivePromptAlwaysLastWhenIdle:
 *       Whenever lifecycle = "Idle" and active_prompt_id # 0, the Active Prompt
 *       exists, has kind = "prompt", and is strictly the last block in `blocks`.
 *   - AtMostOneActivePrompt:
 *       At most one block has kind = "prompt", its id equals active_prompt_id,
 *       and whenever active_prompt_id # 0 that block exists with kind = "prompt".
 *   - ReadOnlyHistoryDisjointFromActivePrompt:
 *       Whenever active_prompt_id # 0, every historical block ("command",
 *       "output", "blank") ends strictly above active_prompt.start, so history
 *       and background `cmd &` output never overlap or land below Active Prompt.
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    MaxCmds,        \* Max commands submitted in one trace, e.g. 2
    MaxLines,       \* Max total buffer lines modeled, e.g. 8
    MaxPromptLines  \* Max lines in Active Prompt, e.g. 2

ASSUME MaxCmds >= 1 /\ MaxLines >= 4 /\ MaxPromptLines >= 1 /\ MaxPromptLines <= MaxLines

BlockKinds == {"command", "output", "prompt", "blank"}
BlockIdDomain == 1..(MaxLines + 2)
OptBlockId == 0..(MaxLines + 2)
CmdIdDomain == 1..MaxCmds
OptCmdId == 0..MaxCmds

VARIABLES
    blocks,             \* Seq([id, kind, cmd_id, start, end, has_lines])
    active_prompt_id,   \* OptBlockId (0 = nil)
    prompt_empty,       \* BOOLEAN: whether Active Prompt matches "^%s*$"
    stashed_draft_lines,\* 0..MaxPromptLines: line count of stashed_prompt_draft (0 = nil)
    lifecycle,          \* "Idle" | "Running"
    running_cmd_id,     \* OptCmdId (0 = nil)
    next_cmd_id,        \* 1..(MaxCmds + 1)
    pending_finish,     \* SUBSET CmdIdDomain: submitted commands awaiting finish_command
    bg_cmds,            \* SUBSET CmdIdDomain: `cmd &` jobs whose pipe reader may still append_output
    bg_pending_mark,    \* SUBSET CmdIdDomain: `cmd &` jobs awaiting mark_backgrounded before finish_command
    buffer_line_count   \* 1..MaxLines

vars == <<
    blocks, active_prompt_id, prompt_empty, stashed_draft_lines, lifecycle,
    running_cmd_id, next_cmd_id, pending_finish, bg_cmds, bg_pending_mark,
    buffer_line_count
>>

-----------------------------------------------------------------------------
\* Helpers mirroring lua/nvsh_bridge.lua & Neovim right_gravity=true extmarks

\* Smallest unused block id in BlockIdDomain (Lua only tests block.id for equality).
UsedBlockIds(bs) == { bs[i].id : i \in 1..Len(bs) }

AllocBlockId(bs) ==
    CHOOSE id \in BlockIdDomain : id \notin UsedBlockIds(bs)

AllocBlockIdExcluding(bs, excl) ==
    CHOOSE id \in BlockIdDomain : id \notin (UsedBlockIds(bs) \cup {excl})

\* find_block_by_id(sess, sess.active_prompt_id) -> index (0 if absent)
FindBlockIdxById(bs, id) ==
    IF id # 0 /\ \E i \in 1..Len(bs) : bs[i].id = id
    THEN CHOOSE i \in 1..Len(bs) : bs[i].id = id
    ELSE 0

PromptIdx == FindBlockIdxById(blocks, active_prompt_id)

\* Lookup output block index for cmd_id (mirrors sess.blocks_by_cmd_id[cmd_id].output_block)
FindOutputIdxByCmd(bs, c) ==
    IF c # 0 /\ \E i \in 1..Len(bs) : bs[i].kind = "output" /\ bs[i].cmd_id = c
    THEN CHOOSE i \in 1..Len(bs) : bs[i].kind = "output" /\ bs[i].cmd_id = c
    ELSE 0

\* Exact Neovim extmark row shift under nvim_buf_set_lines(buf, s, e, false, repl)
\* when every start_mark and end_mark has right_gravity = true (set_block_marks, lines 199-211).
ShiftRow(r, s, e, new_len) ==
    IF r < s THEN r
    ELSE IF r >= e THEN r + new_len - (e - s)
    ELSE s

ShiftBlock(b, s, e, new_len) ==
    LET ns == ShiftRow(b.start, s, e, new_len)
        ne == ShiftRow(b.end, s, e, new_len)
    IN [b EXCEPT !.start = ns, !.end = IF ne >= ns THEN ne ELSE ns]

ShiftBlocks(bs, s, e, new_len) ==
    [i \in 1..Len(bs) |-> ShiftBlock(bs[i], s, e, new_len)]

\* in_readonly_zone(sess, row) check for Active Prompt mutability (lines 326-337):
\* Buffer is mutable on Active Prompt iff lifecycle == "idle", active_prompt_id exists,
\* and Active Prompt is strictly the last block (idx == #sess.blocks).
PromptIsEditable ==
    /\ lifecycle = "Idle"
    /\ active_prompt_id # 0
    /\ PromptIdx # 0
    /\ PromptIdx = Len(blocks)

TypeOK ==
    /\ Len(blocks) <= MaxLines + 1
    /\ \A i \in 1..Len(blocks) :
         /\ blocks[i].id \in BlockIdDomain
         /\ blocks[i].kind \in BlockKinds
         /\ blocks[i].cmd_id \in OptCmdId
         /\ blocks[i].start \in 0..MaxLines
         /\ blocks[i].end \in 0..MaxLines
         /\ blocks[i].has_lines \in BOOLEAN
    /\ active_prompt_id \in OptBlockId
    /\ prompt_empty \in BOOLEAN
    /\ stashed_draft_lines \in 0..MaxPromptLines
    /\ lifecycle \in {"Idle", "Running"}
    /\ running_cmd_id \in OptCmdId
    /\ next_cmd_id \in 1..(MaxCmds + 1)
    /\ pending_finish \subseteq CmdIdDomain
    /\ bg_cmds \subseteq CmdIdDomain
    /\ bg_pending_mark \subseteq bg_cmds
    /\ buffer_line_count \in 1..MaxLines

-----------------------------------------------------------------------------
\* Initial state: create_session_buffer -> create_prompt_at_bottom (lines 2546-2650)

Init ==
    /\ blocks            = <<[id |-> 1, kind |-> "prompt", cmd_id |-> 0,
                              start |-> 0, end |-> 0, has_lines |-> FALSE]>>
    /\ active_prompt_id    = 1
    /\ prompt_empty        = TRUE
    /\ stashed_draft_lines = 0
    /\ lifecycle           = "Idle"
    /\ running_cmd_id    = 0
    /\ next_cmd_id       = 1
    /\ pending_finish    = {}
    /\ bg_cmds           = {}
    /\ bg_pending_mark   = {}
    /\ buffer_line_count = 1

-----------------------------------------------------------------------------
\* 1. User editing inside Active Prompt

\* Typing or clearing text within existing Active Prompt lines (no line count change).
UserTogglePromptText ==
    /\ PromptIsEditable
    /\ prompt_empty' = ~prompt_empty
    /\ UNCHANGED <<blocks, active_prompt_id, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark, buffer_line_count>>

\* insert_newline_in_prompt (<S-CR>/<M-CR>/incomplete <CR>, lines 809-842)
\* or Normal `o` + sync_active_prompt_end (lines 286-322).
InsertNewlineInPrompt ==
    /\ PromptIsEditable
    /\ LET ap == blocks[PromptIdx]
           plen == ap.end - ap.start + 1
       IN
       /\ plen < MaxPromptLines
       /\ buffer_line_count + 1 <= MaxLines
       /\ blocks' = [blocks EXCEPT ![PromptIdx].end = ap.end + 1]
       /\ buffer_line_count' = buffer_line_count + 1
    /\ UNCHANGED <<active_prompt_id, prompt_empty, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

\* Normal `dd` keymap inside Active Prompt (lines 2347-2381).
NormalDDPrompt ==
    /\ PromptIsEditable
    /\ LET ap == blocks[PromptIdx]
           ps == ap.start
           pe == ap.end
       IN
       \E r \in ps..pe, count \in 1..MaxPromptLines :
         LET del_end == IF r + count - 1 < pe THEN r + count - 1 ELSE pe
             del_n   == del_end - r + 1
         IN
         IF r = ps /\ del_end >= pe THEN
           \* Clears whole Active Prompt in place to a single empty line.
           /\ blocks' = [blocks EXCEPT ![PromptIdx].start = ps, ![PromptIdx].end = ps]
           /\ buffer_line_count' = buffer_line_count - (pe - ps)
           /\ prompt_empty' = TRUE
         ELSE
           \* Deletes strict subset of Active Prompt lines.
           /\ blocks' = [blocks EXCEPT ![PromptIdx].start = ps, ![PromptIdx].end = pe - del_n]
           /\ buffer_line_count' = buffer_line_count - del_n
           /\ prompt_empty' \in BOOLEAN
    /\ UNCHANGED <<active_prompt_id, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

\* Visual delete (`V...d`) inside Active Prompt followed immediately by
\* TextChanged -> update_modifiable -> sync_active_prompt_end recovery (lines 286-364).
VisualDeletePrompt ==
    /\ PromptIsEditable
    /\ LET idx == PromptIdx
           ap  == blocks[idx]
           ps  == ap.start
           pe  == ap.end
       IN
       \E r1 \in ps..pe : \E r2 \in r1..pe :
         LET del_n == r2 - r1 + 1
             \* Neovim raw delete: buffer never drops below 1 line.
             emptied_buf == (buffer_line_count <= del_n)
             raw_lc      == IF emptied_buf THEN 1 ELSE buffer_line_count - del_n
             sh          == ShiftBlocks(blocks, r1, r2 + 1, IF emptied_buf THEN 1 ELSE 0)
             \* sync_active_prompt_end (lines 294-319):
             last_row       == raw_lc - 1
             expected_start == IF idx > 1 THEN sh[idx - 1].end + 1 ELSE 0
         IN
         IF last_row < expected_start THEN
           \* Deleted entire Active Prompt below history -> insert {""} at expected_start.
           /\ blocks' = [sh EXCEPT ![idx].start = expected_start, ![idx].end = expected_start]
           /\ buffer_line_count' = raw_lc + 1
           /\ prompt_empty' = TRUE
         ELSE
           /\ LET new_start == IF expected_start <= last_row THEN expected_start ELSE last_row IN
              blocks' = [sh EXCEPT ![idx].start = new_start, ![idx].end = last_row]
           /\ buffer_line_count' = raw_lc
           /\ prompt_empty' \in IF (r1 = ps /\ r2 = pe) THEN {TRUE} ELSE BOOLEAN
    /\ UNCHANGED <<active_prompt_id, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

-----------------------------------------------------------------------------
\* 2. Prompt Enter & Command Submission (lua/nvsh_bridge.lua:614-903)

\* handle_enter_in_prompt on empty/whitespace Active Prompt (lines 844-876):
\* converts prompt -> "blank" (1 line "$ ") and appends a new Active Prompt at bottom.
EmptyEnterInPrompt ==
    /\ active_prompt_id # 0
    /\ PromptIdx # 0
    /\ prompt_empty
    /\ LET idx   == PromptIdx
           ap    == blocks[idx]
           ps    == ap.start
           pe    == ap.end
           mid_lc == buffer_line_count - (pe - ps)
       IN
       /\ mid_lc + 1 <= MaxLines
       /\ LET sh      == ShiftBlocks(blocks, ps, pe + 1, 1)
              mid_bs  == [sh EXCEPT ![idx].kind = "blank", ![idx].start = ps, ![idx].end = ps]
              new_id  == AllocBlockId(mid_bs)
              new_ap  == [id |-> new_id, kind |-> "prompt", cmd_id |-> 0,
                          start |-> mid_lc, end |-> mid_lc, has_lines |-> FALSE]
          IN
          /\ blocks'            = Append(mid_bs, new_ap)
          /\ active_prompt_id'  = new_id
          /\ prompt_empty'      = TRUE
          /\ buffer_line_count' = mid_lc + 1
    /\ UNCHANGED <<stashed_draft_lines, lifecycle, running_cmd_id, next_cmd_id,
                   pending_finish, bg_cmds, bg_pending_mark>>

\* submit_text_as_new_block(..., reuse_prompt_block = prompt) (lines 624-631, 715-780):
\* converts Active Prompt -> "command", inserts placeholder "output" block right after it.
SubmitFromPrompt(is_bg) ==
    /\ is_bg \in BOOLEAN
    /\ lifecycle = "Idle"
    /\ active_prompt_id # 0
    /\ PromptIdx # 0
    /\ ~prompt_empty
    /\ next_cmd_id <= MaxCmds
    /\ buffer_line_count + 1 <= MaxLines
    /\ LET idx       == PromptIdx
           ap        == blocks[idx]
           ps        == ap.start
           pe        == ap.end
           cmd       == next_cmd_id
           out_start == pe + 1
           sh        == ShiftBlocks(blocks, ps, pe + 1, (pe - ps + 1) + 1)
           cmd_blk   == [sh[idx] EXCEPT !.kind = "command", !.cmd_id = cmd,
                                        !.start = ps, !.end = pe]
           out_id    == AllocBlockId(blocks)
           out_blk   == [id |-> out_id, kind |-> "output", cmd_id |-> cmd,
                         start |-> out_start, end |-> out_start, has_lines |-> FALSE]
       IN
       /\ blocks'              = SubSeq(sh, 1, idx - 1) \o <<cmd_blk, out_blk>> \o SubSeq(sh, idx + 1, Len(sh))
       /\ active_prompt_id'    = 0
       /\ prompt_empty'        = TRUE
       /\ stashed_draft_lines' = 0
       /\ lifecycle'           = "Running"
       /\ running_cmd_id'      = cmd
       /\ next_cmd_id'         = cmd + 1
       /\ pending_finish'      = pending_finish \cup {cmd}
       /\ bg_cmds'             = IF is_bg THEN bg_cmds \cup {cmd} ELSE bg_cmds
       /\ bg_pending_mark'     = IF is_bg THEN bg_pending_mark \cup {cmd} ELSE bg_pending_mark
       /\ buffer_line_count'   = buffer_line_count + 1

\* submit_text_as_new_block(..., reuse_prompt_block = nil) while Idle
\* (handle_normal_enter on historical command header, :NvshPipe, or History Buffer <CR>).
\* Unconditionally removes Active Prompt (stashing non-empty draft line count to restore
\* at the bottom when the command finishes or backgrounds), then appends new
\* "command" + "output" blocks at buffer bottom.
SubmitReplayWhileIdle(is_bg) ==
    /\ is_bg \in BOOLEAN
    /\ lifecycle = "Idle"
    /\ next_cmd_id <= MaxCmds
    /\ LET cmd   == next_cmd_id
           idx   == PromptIdx
           rm_ap == (active_prompt_id # 0) /\ (idx # 0)
           \* Step 1: unconditionally remove active prompt (stashing any non-empty draft)
           ap_s   == IF rm_ap THEN blocks[idx].start ELSE 0
           ap_e   == IF rm_ap THEN blocks[idx].end ELSE 0
           ap_len == ap_e - ap_s + 1
           emptied_by_rm == rm_ap /\ (buffer_line_count <= ap_len)
           sh1    == IF ~rm_ap THEN blocks
                     ELSE ShiftBlocks(blocks, ap_s, ap_e + 1, IF emptied_by_rm THEN 1 ELSE 0)
           bs1    == IF ~rm_ap THEN blocks
                     ELSE SubSeq(sh1, 1, idx - 1) \o SubSeq(sh1, idx + 1, Len(sh1))
           lc1    == IF ~rm_ap THEN buffer_line_count
                     ELSE IF emptied_by_rm THEN 1
                     ELSE buffer_line_count - ap_len
           \* Step 2: append 1-line command header + 1-line output placeholder
           replace_first == (Len(bs1) = 0 /\ lc1 = 1 /\ emptied_by_rm)
           insert_row    == IF replace_first THEN 0 ELSE lc1
           new_lc        == IF replace_first THEN 2 ELSE lc1 + 2
           cmd_blk_id    == AllocBlockId(bs1)
           out_blk_id    == AllocBlockIdExcluding(bs1, cmd_blk_id)
           cmd_blk       == [id |-> cmd_blk_id, kind |-> "command", cmd_id |-> cmd,
                             start |-> insert_row, end |-> insert_row, has_lines |-> FALSE]
           out_blk       == [id |-> out_blk_id, kind |-> "output", cmd_id |-> cmd,
                             start |-> insert_row + 1, end |-> insert_row + 1, has_lines |-> FALSE]
       IN
       /\ new_lc <= MaxLines
       /\ blocks'              = bs1 \o <<cmd_blk, out_blk>>
       /\ active_prompt_id'    = 0
       /\ prompt_empty'        = TRUE
       /\ stashed_draft_lines' = IF rm_ap /\ ~prompt_empty THEN ap_len ELSE stashed_draft_lines
       /\ lifecycle'           = "Running"
       /\ running_cmd_id'      = cmd
       /\ next_cmd_id'         = cmd + 1
       /\ pending_finish'      = pending_finish \cup {cmd}
       /\ bg_cmds'             = IF is_bg THEN bg_cmds \cup {cmd} ELSE bg_cmds
       /\ bg_pending_mark'     = IF is_bg THEN bg_pending_mark \cup {cmd} ELSE bg_pending_mark
       /\ buffer_line_count'   = new_lc

-----------------------------------------------------------------------------
\* 3. Rust -> Lua Bridge Events (_G.nvsh_bridge.*)

\* _G.nvsh_bridge.mark_backgrounded(buf, cmd_id)
MarkBackgrounded(c) ==
    /\ c \in bg_pending_mark
    /\ LET plen == IF stashed_draft_lines > 0 THEN stashed_draft_lines ELSE 1 IN
       /\ (active_prompt_id # 0) \/ (buffer_line_count + plen <= MaxLines)
       /\ bg_pending_mark' = bg_pending_mark \ {c}
       /\ IF running_cmd_id = c THEN
            /\ running_cmd_id' = 0
            /\ lifecycle'      = "Idle"
          ELSE
            UNCHANGED <<running_cmd_id, lifecycle>>
       /\ IF active_prompt_id = 0 THEN
            LET pid == AllocBlockId(blocks)
                ap  == [id |-> pid, kind |-> "prompt", cmd_id |-> 0,
                        start |-> buffer_line_count,
                        end |-> buffer_line_count + plen - 1,
                        has_lines |-> FALSE]
            IN
            /\ blocks'              = Append(blocks, ap)
            /\ active_prompt_id'    = pid
            /\ prompt_empty'        = (stashed_draft_lines = 0)
            /\ stashed_draft_lines' = 0
            /\ buffer_line_count'   = buffer_line_count + plen
          ELSE
            UNCHANGED <<blocks, active_prompt_id, prompt_empty, stashed_draft_lines, buffer_line_count>>
    /\ UNCHANGED <<next_cmd_id, pending_finish, bg_cmds>>

\* _G.nvsh_bridge.append_output(buf, cmd_id, lines) (lines 2851-2921)
\* Streams 1 or 2 lines to either a running foreground command or a background `cmd &` job,
\* shifting all subsequent block marks via Neovim's right_gravity=true extmarks.
AppendOutput(c, k) ==
    /\ c \in (pending_finish \cup bg_cmds)
    /\ k \in {1, 2}
    /\ LET oidx == FindOutputIdxByCmd(blocks, c) IN
       /\ oidx # 0
       /\ LET ob == blocks[oidx]
              s  == ob.start
              e  == ob.end
          IN
          IF ~ob.has_lines THEN
            LET delta == k - 1
                sh    == ShiftBlocks(blocks, s, s + 1, k)
            IN
            /\ buffer_line_count + delta <= MaxLines
            /\ blocks' = [sh EXCEPT ![oidx].start = s,
                                    ![oidx].end = s + k - 1,
                                    ![oidx].has_lines = TRUE]
            /\ buffer_line_count' = buffer_line_count + delta
          ELSE
            LET sh == ShiftBlocks(blocks, e + 1, e + 1, k) IN
            /\ buffer_line_count + k <= MaxLines
            /\ blocks' = [sh EXCEPT ![oidx].start = s,
                                    ![oidx].end = e + k]
            /\ buffer_line_count' = buffer_line_count + k
    /\ UNCHANGED <<active_prompt_id, prompt_empty, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

\* _G.nvsh_bridge.finish_command(buf, cmd_id, ...)
\* For `cmd &` jobs, ShellEngine::execute_background_command sends Backgrounded before Finished.
FinishCommand(c) ==
    /\ c \in pending_finish
    /\ c \notin bg_pending_mark
    /\ LET plen == IF stashed_draft_lines > 0 THEN stashed_draft_lines ELSE 1 IN
       /\ (active_prompt_id # 0) \/ (buffer_line_count + plen <= MaxLines)
       /\ pending_finish' = pending_finish \ {c}
       /\ IF running_cmd_id = c THEN
            /\ running_cmd_id' = 0
            /\ lifecycle'      = "Idle"
          ELSE
            UNCHANGED <<running_cmd_id, lifecycle>>
       /\ IF active_prompt_id = 0 THEN
            LET pid == AllocBlockId(blocks)
                ap  == [id |-> pid, kind |-> "prompt", cmd_id |-> 0,
                        start |-> buffer_line_count,
                        end |-> buffer_line_count + plen - 1,
                        has_lines |-> FALSE]
            IN
            /\ blocks'              = Append(blocks, ap)
            /\ active_prompt_id'    = pid
            /\ prompt_empty'        = (stashed_draft_lines = 0)
            /\ stashed_draft_lines' = 0
            /\ buffer_line_count'   = buffer_line_count + plen
          ELSE
            UNCHANGED <<blocks, active_prompt_id, prompt_empty, stashed_draft_lines, buffer_line_count>>
    /\ UNCHANGED <<next_cmd_id, bg_cmds, bg_pending_mark>>

\* _G.nvsh_bridge.insert_snapshot(buf, lines) (lines 3295-3365)
\* Triggered by Escape Chord (<C-\><C-n>) in Passthrough Mode (src/app.rs:234);
\* modeled while a foreground command is running or right after it finishes.
InsertSnapshot(k) ==
    /\ k \in {1, 2}
    /\ next_cmd_id > 1
    /\ LET tidx == FindOutputIdxByCmd(blocks, running_cmd_id) IN
       IF tidx # 0 THEN
         LET tb == blocks[tidx]
             s  == tb.start
             e  == tb.end
         IN
         IF ~tb.has_lines THEN
           LET delta == k - 1
               sh    == ShiftBlocks(blocks, s, s + 1, k)
           IN
           /\ buffer_line_count + delta <= MaxLines
           /\ blocks' = [sh EXCEPT ![tidx].start = s,
                                   ![tidx].end = s + k - 1,
                                   ![tidx].has_lines = TRUE]
           /\ buffer_line_count' = buffer_line_count + delta
         ELSE
           LET sh == ShiftBlocks(blocks, e + 1, e + 1, k) IN
           /\ buffer_line_count + k <= MaxLines
           /\ blocks' = [sh EXCEPT ![tidx].start = s,
                                   ![tidx].end = e + k]
           /\ buffer_line_count' = buffer_line_count + k
       ELSE
         /\ buffer_line_count + k <= MaxLines
         /\ LET idx     == PromptIdx
                snap_id == AllocBlockId(blocks)
            IN
            IF idx # 0 THEN
              LET aps      == blocks[idx].start
                  ape      == blocks[idx].end
                  sh       == ShiftBlocks(blocks, aps, aps, k)
                  sh2      == [sh EXCEPT ![idx].start = aps + k, ![idx].end = ape + k]
                  snap_blk == [id |-> snap_id, kind |-> "output", cmd_id |-> 0,
                               start |-> aps, end |-> aps + k - 1, has_lines |-> TRUE]
              IN
              /\ blocks' = SubSeq(sh2, 1, idx - 1) \o <<snap_blk>> \o SubSeq(sh2, idx, Len(sh2))
              /\ buffer_line_count' = buffer_line_count + k
            ELSE
              LET snap_blk == [id |-> snap_id, kind |-> "output", cmd_id |-> 0,
                               start |-> buffer_line_count,
                               end |-> buffer_line_count + k - 1,
                               has_lines |-> TRUE]
              IN
              /\ blocks' = Append(blocks, snap_blk)
              /\ buffer_line_count' = buffer_line_count + k
    /\ UNCHANGED <<active_prompt_id, prompt_empty, stashed_draft_lines, lifecycle, running_cmd_id,
                   next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

\* _G.nvsh_bridge.insert_rc_output(buf, label, lines)
\* Prepends a finished, folded startup RC execution (1-line command header + k output lines)
\* at rows [0, 0] and [1, k], shifting all existing right_gravity=true block marks by +(1 + k).
InsertRcOutput(k) ==
    /\ k \in {1, 2}
    /\ next_cmd_id <= MaxCmds
    /\ buffer_line_count + 1 + k <= MaxLines
    /\ LET cmd        == next_cmd_id
           sh         == ShiftBlocks(blocks, 0, 0, 1 + k)
           cmd_blk_id == AllocBlockId(blocks)
           out_blk_id == AllocBlockIdExcluding(blocks, cmd_blk_id)
           cmd_blk    == [id |-> cmd_blk_id, kind |-> "command", cmd_id |-> cmd,
                          start |-> 0, end |-> 0, has_lines |-> FALSE]
           out_blk    == [id |-> out_blk_id, kind |-> "output", cmd_id |-> cmd,
                          start |-> 1, end |-> k, has_lines |-> TRUE]
       IN
       /\ blocks'            = <<cmd_blk, out_blk>> \o sh
       /\ next_cmd_id'       = cmd + 1
       /\ buffer_line_count' = buffer_line_count + 1 + k
    /\ UNCHANGED <<active_prompt_id, prompt_empty, stashed_draft_lines, lifecycle,
                   running_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

\* clear_session_buffer (:NvshClear / :Clear)
ClearSessionBuffer ==
    /\ lifecycle = "Idle"
    /\ blocks'              = <<[id |-> 1, kind |-> "prompt", cmd_id |-> 0,
                                 start |-> 0, end |-> 0, has_lines |-> FALSE]>>
    /\ active_prompt_id'    = 1
    /\ prompt_empty'        = TRUE
    /\ stashed_draft_lines' = 0
    /\ lifecycle'           = "Idle"
    /\ running_cmd_id'      = 0
    /\ buffer_line_count'   = 1
    /\ UNCHANGED <<next_cmd_id, pending_finish, bg_cmds, bg_pending_mark>>

-----------------------------------------------------------------------------
Next ==
    \/ UserTogglePromptText
    \/ InsertNewlineInPrompt
    \/ NormalDDPrompt
    \/ VisualDeletePrompt
    \/ EmptyEnterInPrompt
    \/ \E is_bg \in BOOLEAN : SubmitFromPrompt(is_bg)
    \/ \E is_bg \in BOOLEAN : SubmitReplayWhileIdle(is_bg)
    \/ \E c \in CmdIdDomain : MarkBackgrounded(c)
    \/ \E c \in CmdIdDomain, k \in {1, 2} : AppendOutput(c, k)
    \/ \E c \in CmdIdDomain : FinishCommand(c)
    \/ \E k \in {1, 2} : InsertSnapshot(k)
    \/ \E k \in {1, 2} : InsertRcOutput(k)
    \/ ClearSessionBuffer

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Safety Invariants

\* 1. Blocks strictly partition [0, buffer_line_count - 1] with zero gaps and zero overlaps.
BlocksStrictlyPartitionBuffer ==
    /\ Len(blocks) >= 1
    /\ buffer_line_count >= 1
    /\ blocks[1].start = 0
    /\ blocks[Len(blocks)].end = buffer_line_count - 1
    /\ \A i \in 1..Len(blocks) :
         /\ 0 <= blocks[i].start
         /\ blocks[i].start <= blocks[i].end
         /\ blocks[i].end < buffer_line_count
    /\ \A i \in 1..(Len(blocks) - 1) :
         blocks[i].end + 1 = blocks[i + 1].start

\* 2. Whenever Idle with an Active Prompt, the Active Prompt exists, has kind "prompt",
\*    and is strictly the last block in `blocks`.
ActivePromptAlwaysLastWhenIdle ==
    (lifecycle = "Idle" /\ active_prompt_id # 0) =>
        /\ Len(blocks) >= 1
        /\ PromptIdx = Len(blocks)
        /\ blocks[Len(blocks)].id = active_prompt_id
        /\ blocks[Len(blocks)].kind = "prompt"

\* 3. At most one block in `blocks` has kind = "prompt", and it matches active_prompt_id.
AtMostOneActivePrompt ==
    /\ Cardinality({ i \in 1..Len(blocks) : blocks[i].kind = "prompt" }) <= 1
    /\ \A i \in 1..Len(blocks) :
         (blocks[i].kind = "prompt") => (blocks[i].id = active_prompt_id)
    /\ (active_prompt_id # 0) =>
         (\E i \in 1..Len(blocks) : blocks[i].id = active_prompt_id /\ blocks[i].kind = "prompt")

\* 4. Whenever an Active Prompt exists, every historical block ("command", "output", "blank")
\*    ends strictly above active_prompt.start (no overlap, no history below Active Prompt).
ReadOnlyHistoryDisjointFromActivePrompt ==
    (active_prompt_id # 0) =>
        /\ PromptIdx # 0
        /\ LET ps == blocks[PromptIdx].start IN
           \A i \in 1..Len(blocks) :
             (blocks[i].kind \in {"command", "output", "blank"}) =>
                 blocks[i].end < ps

=============================================================================
