local S = require("nvsh.state")
local blocks = require("nvsh.blocks")
local history = require("nvsh.history")
local lsp = require("nvsh.lsp")
local nav = require("nvsh.nav")
local prompt = require("nvsh.prompt")

local configure_session_window = S.configure_session_window
local count_non_floating_wins = S.count_non_floating_wins
local emit_user_event = S.emit_user_event
local find_other_non_floating_window = S.find_other_non_floating_window
local is_blank_unnamed_buffer = S.is_blank_unnamed_buffer
local is_floating_win = S.is_floating_win
local normalize_rc_specs = S.normalize_rc_specs
local resolve_initial_cwd = S.resolve_initial_cwd
local safe_rpcnotify = S.safe_rpcnotify
local sync_window_lcd_for_win = S.sync_window_lcd_for_win
local with_window_policy_suppressed = S.with_window_policy_suppressed

local create_prompt_at_bottom = blocks.create_prompt_at_bottom
local effective_shiftwidth = blocks.effective_shiftwidth
local extract_block_command = blocks.extract_block_command
local find_block_at = blocks.find_block_at
local find_block_by_id = blocks.find_block_by_id
local focus_prompt = blocks.focus_prompt
local get_block_range = blocks.get_block_range
local in_readonly_zone = blocks.in_readonly_zone
local load_text_into_active_prompt = blocks.load_text_into_active_prompt
local refresh_prompt_prefix = blocks.refresh_prompt_prefix
local restore_immutable_history_if_tampered = blocks.restore_immutable_history_if_tampered
local set_block_marks = blocks.set_block_marks
local sync_active_prompt_end = blocks.sync_active_prompt_end
local update_modifiable = blocks.update_modifiable
local with_modifiable = blocks.with_modifiable

local open_history_buffer = history.open_history_buffer

local get_active_prompt_start = lsp.get_active_prompt_start
local maybe_trigger_closing_on_type_format = lsp.maybe_trigger_closing_on_type_format
local request_lsp_on_type_format = lsp.request_lsp_on_type_format
local request_prompt_diagnostics = lsp.request_prompt_diagnostics
local start_session_lsp = lsp.start_session_lsp
local stop_session_lsp = lsp.stop_session_lsp

local clear_session_buffer = nav.clear_session_buffer
local execution_diff = nav.execution_diff
local jump_command_header = nav.jump_command_header
local pipe_filter_command = nav.pipe_filter_command
local quickfix_from_output = nav.quickfix_from_output
local select_arg_textobj = nav.select_arg_textobj
local select_command_textobj = nav.select_command_textobj
local select_output_textobj = nav.select_output_textobj
local select_pipe_textobj = nav.select_pipe_textobj

local handle_enter_in_prompt = prompt.handle_enter_in_prompt
local handle_normal_enter = prompt.handle_normal_enter
local insert_newline_in_prompt = prompt.insert_newline_in_prompt
local step_history = prompt.step_history

local M = {}

local close_exited_session
local create_session_buffer
local enqueue_window_reconcile

-- ============================================================================
-- Session Buffer Lifecycle & Attachment (ADR-0001)
-- ============================================================================

local function cleanup_session(buf)
  local sess = S.sessions[buf]
  if not sess or sess.destroyed then
    return
  end
  stop_session_lsp(sess)
  sess.stashed_prompt_draft = nil
  sess.destroyed = true
  S.sessions[buf] = nil
  if S.active_session_buf == buf then
    S.active_session_buf = nil
  end
  if S.last_session_buf == buf then
    S.last_session_buf = nil
    for other_buf, other_sess in pairs(S.sessions) do
      if vim.api.nvim_buf_is_valid(other_buf) and not other_sess.exited then
        S.last_session_buf = other_buf
        break
      end
    end
  end
  safe_rpcnotify("nvsh_session_destroyed", buf)
end

local function attach_session_buffer(sess)
  local buf = sess.buf
  local bgroup = vim.api.nvim_create_augroup("NvshSession_" .. tostring(buf), { clear = true })

  -- Prompt & execution enter/completion/history mappings
  vim.keymap.set("i", "<CR>", function()
    if vim.fn.pumvisible() == 1 and vim.fn.complete_info({ "selected" }).selected ~= -1 then
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<C-y>", true, false, true), "n", false)
      return
    end
    handle_enter_in_prompt(sess)
  end, { buffer = buf, silent = true })
  vim.keymap.set("i", "<S-CR>", function() insert_newline_in_prompt(sess) end, { buffer = buf, silent = true })
  vim.keymap.set("i", "<M-CR>", function() insert_newline_in_prompt(sess) end, { buffer = buf, silent = true })
  vim.keymap.set("n", "<CR>", function() handle_normal_enter(sess) end, { buffer = buf, silent = true })

  vim.keymap.set("i", "<C-l>", function()
    if sess.lifecycle == "idle" and sess.active_prompt_id then
      local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
      if not in_readonly_zone(sess, row0) then
        _G.nvsh_bridge.viewport_clear(buf)
      end
    end
  end, { buffer = buf, silent = true })

  vim.keymap.set("i", "<C-d>", function()
    if sess.lifecycle == "idle" and sess.active_prompt_id then
      local ap = find_block_by_id(sess, sess.active_prompt_id)
      if ap then
        local ps, pe = get_block_range(sess, ap)
        if ps and ps == pe then
          local line = vim.api.nvim_buf_get_lines(buf, ps, ps + 1, false)[1] or ""
          if line == "" then
            vim.schedule(function()
              close_exited_session(sess)
            end)
            return "<Esc>"
          end
        end
      end
    end
    return "<C-d>"
  end, { buffer = buf, expr = true, silent = true })

  vim.keymap.set("i", "<Tab>", function()
    if vim.fn.pumvisible() == 1 then
      return "<C-n>"
    end
    local cursor = vim.api.nvim_win_get_cursor(0)
    local row0 = cursor[1] - 1
    local col = cursor[2]
    local ap = find_block_by_id(sess, sess.active_prompt_id)
    local ps = ap and get_block_range(sess, ap) or nil
    if ps and row0 > ps then
      local cur_line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""
      if cur_line:sub(1, col):match("^%s*$") then
        return string.rep(" ", effective_shiftwidth(buf))
      end
    end
    if S.user_config.lsp.enabled and sess.lsp.client_id and sess.lifecycle == "idle" then
      if not in_readonly_zone(sess, row0) then
        return "<C-x><C-o>"
      end
    end
    return "<Tab>"
  end, { buffer = buf, expr = true, silent = true })

  vim.keymap.set("i", "<S-Tab>", function()
    if vim.fn.pumvisible() == 1 then
      return "<C-p>"
    end
    return "<S-Tab>"
  end, { buffer = buf, expr = true, silent = true })

  vim.keymap.set("n", "K", function()
    if not S.user_config.lsp.enabled or not sess.lsp.client_id or sess.lifecycle ~= "idle" then
      return
    end
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if not in_readonly_zone(sess, row0) then
      vim.lsp.buf.hover()
    end
  end, { buffer = buf, silent = true })

  vim.keymap.set("i", "<C-p>", function()
    if vim.fn.pumvisible() == 1 then
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<C-p>", true, false, true), "n", false)
      return
    end
    step_history(sess, -1)
  end, { buffer = buf, silent = true })
  vim.keymap.set("i", "<C-n>", function()
    if vim.fn.pumvisible() == 1 then
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<C-n>", true, false, true), "n", false)
      return
    end
    step_history(sess, 1)
  end, { buffer = buf, silent = true })
  vim.keymap.set("i", "<Up>", function()
    if vim.fn.pumvisible() == 1 then
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<C-p>", true, false, true), "n", false)
      return
    end
    sync_active_prompt_end(sess)
    local ap = find_block_by_id(sess, sess.active_prompt_id)
    local ps = ap and get_block_range(sess, ap) or nil
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if not ps or row0 <= ps then
      step_history(sess, -1)
    else
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Up>", true, false, true), "n", false)
    end
  end, { buffer = buf, silent = true })
  vim.keymap.set("i", "<Down>", function()
    if vim.fn.pumvisible() == 1 then
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<C-n>", true, false, true), "n", false)
      return
    end
    sync_active_prompt_end(sess)
    local ap = find_block_by_id(sess, sess.active_prompt_id)
    local _, pe = nil, nil
    if ap then
      _, pe = get_block_range(sess, ap)
    end
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if not pe or row0 >= pe then
      step_history(sess, 1)
    else
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Down>", true, false, true), "n", false)
    end
  end, { buffer = buf, silent = true })
  vim.keymap.set("n", "<C-p>", function()
    local row = vim.api.nvim_win_get_cursor(0)[1] - 1
    local block = find_block_at(sess, row)
    if block and block.kind == "prompt" and block.id == sess.active_prompt_id then
      step_history(sess, -1)
    else
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Up>", true, false, true), "n", false)
    end
  end, { buffer = buf, silent = true })
  vim.keymap.set("n", "<C-n>", function()
    local row = vim.api.nvim_win_get_cursor(0)[1] - 1
    local block = find_block_at(sess, row)
    if block and block.kind == "prompt" and block.id == sess.active_prompt_id then
      step_history(sess, 1)
    else
      vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Down>", true, false, true), "n", false)
    end
  end, { buffer = buf, silent = true })

  -- Prevent Insert-mode deletion at col 0 of the Active Prompt start line from joining into read-only history.
  local function guard_prompt_start_col0(lhs)
    vim.keymap.set("i", lhs, function()
      local cursor = vim.api.nvim_win_get_cursor(0)
      local row0 = cursor[1] - 1
      if cursor[2] == 0 then
        local block, bs = find_block_at(sess, row0)
        if block and block.kind == "prompt" and block.id == sess.active_prompt_id and bs == row0 then
          return ""
        end
      end
      return lhs
    end, { buffer = buf, expr = true, silent = true })
  end
  for _, k in ipairs({ "<BS>", "<C-h>", "<C-w>", "<C-u>" }) do
    guard_prompt_start_col0(k)
  end

  -- Guard Normal 'dd' so single-line (or whole) Active Prompt clears text without deleting into read-only history.
  vim.keymap.set("n", "dd", function()
    sync_active_prompt_end(sess)
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if in_readonly_zone(sess, row0) then
      return
    end
    local ap = find_block_by_id(sess, sess.active_prompt_id)
    if not ap then
      return
    end
    local ps, pe = get_block_range(sess, ap)
    if not ps then
      return
    end
    local reg = vim.v.register
    local count = vim.v.count1
    local del_end = math.min(pe, row0 + count - 1)
    local yanked = vim.api.nvim_buf_get_lines(buf, row0, del_end + 1, false)
    if reg ~= "_" then
      vim.fn.setreg(reg, table.concat(yanked, "\n") .. "\n", "l")
    end
    if row0 == ps and del_end >= pe then
      if pe > ps or (yanked[1] or "") ~= "" then
        vim.api.nvim_buf_set_lines(buf, ps, pe + 1, false, { "" })
      end
      set_block_marks(sess, ap, ps, ps)
      vim.api.nvim_win_set_cursor(0, { ps + 1, 0 })
    else
      vim.api.nvim_buf_set_lines(buf, row0, del_end + 1, false, {})
      local new_pe = pe - (del_end - row0 + 1)
      set_block_marks(sess, ap, ps, new_pe)
      vim.api.nvim_win_set_cursor(0, { math.min(row0, new_pe) + 1, 0 })
    end
    refresh_prompt_prefix(sess)
    request_prompt_diagnostics(sess, false)
  end, { buffer = buf, silent = true })

  -- Guard 'O' so it cannot open lines above the Active Prompt boundary
  vim.keymap.set("n", "O", function()
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if in_readonly_zone(sess, row0) then
      return ""
    end
    local block, bs = find_block_at(sess, row0)
    if block and block.kind == "prompt" and bs and row0 <= bs then
      return ""
    end
    sess.lsp.pending_open_line_format = true
    return "O"
  end, { buffer = buf, expr = true, silent = true })

  -- ADR-0002: Normal 'e' on a historical Execution copies its command into Active Prompt & enters Insert Mode
  vim.keymap.set("n", "e", function()
    local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
    if sess.lifecycle == "idle" and in_readonly_zone(sess, row0) then
      local block = find_block_at(sess, row0)
      if block and block.cmd_id then
        local pair = sess.blocks_by_cmd_id[block.cmd_id]
        if pair and pair.cmd_block then
          local cmd_text = extract_block_command(sess, pair.cmd_block)
          load_text_into_active_prompt(sess, cmd_text, true)
          return
        end
      end
    end
    local count = vim.v.count > 0 and tostring(vim.v.count) or ""
    vim.api.nvim_feedkeys(count .. "e", "ni", false)
  end, { buffer = buf, silent = true })

  -- Navigation between Executions
  vim.keymap.set("n", "[[", function() jump_command_header(sess, -1) end, { buffer = buf, silent = true })
  vim.keymap.set("n", "]]", function() jump_command_header(sess, 1) end, { buffer = buf, silent = true })

  -- History Buffer shortcut
  vim.keymap.set("n", "q$", open_history_buffer, { buffer = buf, silent = true })

  -- Shell Text Objects (x and o modes)
  vim.keymap.set({ "x", "o" }, "io", function() select_output_textobj(sess, false) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ao", function() select_output_textobj(sess, true) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ic", function() select_command_textobj(sess, false) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ac", function() select_command_textobj(sess, true) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ia", function() select_arg_textobj(sess, false) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "aa", function() select_arg_textobj(sess, true) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ip", function() select_pipe_textobj(sess, false) end, { buffer = buf, silent = true })
  vim.keymap.set({ "x", "o" }, "ap", function() select_pipe_textobj(sess, true) end, { buffer = buf, silent = true })

  -- ADR-0002: Pipe Filter via Visual '!' inside read-only Output Blocks
  vim.keymap.set("x", "!", function()
    local r1 = vim.fn.line("v") - 1
    local r2 = vim.fn.line(".") - 1
    if in_readonly_zone(sess, r1) or in_readonly_zone(sess, r2) then
      return ":NvshPipe "
    end
    return "!"
  end, { buffer = buf, expr = true })

  -- ADR-0003: Lifecycle-driven Insert vs Passthrough entry
  local function map_insert_entry(lhs)
    vim.keymap.set("n", lhs, function()
      if sess.lifecycle == "running" then
        if lhs == "i" or lhs == "I" or lhs == "a" or lhs == "A" then
          safe_rpcnotify("nvsh_enter_passthrough", buf)
        end
        return
      end

      update_modifiable(sess)
      local cursor = vim.api.nvim_win_get_cursor(0)
      local row0 = cursor[1] - 1
      if in_readonly_zone(sess, row0) then
        local ap = find_block_by_id(sess, sess.active_prompt_id)
        if ap then
          focus_prompt(sess, ap, false)
          vim.api.nvim_feedkeys("A", "ni", false)
          return
        end
      end

      if lhs == "o" then
        sess.lsp.pending_open_line_format = true
      end
      local count = vim.v.count > 0 and tostring(vim.v.count) or ""
      vim.api.nvim_feedkeys(count .. lhs, "ni", false)
    end, { buffer = buf, silent = true })
  end

  for _, k in ipairs({ "i", "I", "a", "A", "o" }) do
    map_insert_entry(k)
  end

  -- Buffer-local commands
  vim.api.nvim_buf_create_user_command(buf, "NvshClear", function() clear_session_buffer(sess) end, {})
  vim.api.nvim_buf_create_user_command(buf, "Clear", function() clear_session_buffer(sess) end, {})
  vim.api.nvim_buf_create_user_command(buf, "NvshPipe", function(opts) pipe_filter_command(sess, opts) end, {
    range = true,
    nargs = "+",
  })
  vim.api.nvim_buf_create_user_command(buf, "NvshQuickfix", function(opts) quickfix_from_output(sess, opts) end, {
    nargs = "?",
  })
  vim.api.nvim_buf_create_user_command(buf, "NvshDiff", function(opts) execution_diff(sess, opts) end, {
    nargs = "*",
  })

  vim.api.nvim_buf_call(buf, function()
    vim.cmd([[cnoreabbrev <buffer> <expr> clear (getcmdtype() == ':' && getcmdline() ==# 'clear') ? 'NvshClear' : 'clear']])
  end)

  -- Guard immutable history against upward operators (dk, dgg, gu1G) and Ex ranges (:2d, :%s).
  vim.api.nvim_buf_attach(buf, false, {
    on_lines = function(_, b, _, first, last, new_last)
      local s = S.sessions[b]
      if not s or s.destroyed then
        return true
      end
      if s.internal_edit then
        return
      end
      local snap = s.immutable_snapshot
      if snap and snap.count > 0 then
        local cur_p = s.history_tampered and s.history_tampered.prefix_end or snap.count
        if first < cur_p then
          if last <= cur_p then
            cur_p = math.max(0, cur_p + (new_last - last))
          elseif new_last < last then
            cur_p = math.max(0, new_last)
          end
          s.history_tampered = { prefix_end = cur_p }
          vim.schedule(function()
            if not s.destroyed and vim.api.nvim_buf_is_valid(b) then
              restore_immutable_history_if_tampered(s)
            end
          end)
        end
      end
    end,
  })

  -- Buffer-local autocmds
  vim.api.nvim_create_autocmd({ "CursorMoved", "CursorMovedI", "ModeChanged", "TextChanged", "TextChangedI", "InsertLeave" }, {
    group = bgroup,
    buffer = buf,
    callback = function(ev)
      if restore_immutable_history_if_tampered(sess) then
        return
      end
      update_modifiable(sess)
      if sess.lifecycle == "idle" and not sess.internal_edit then
        if ev.event == "TextChangedI" and not sess.lsp.applying_on_type then
          maybe_trigger_closing_on_type_format(sess)
        end
        request_prompt_diagnostics(sess, false)
      end
    end,
  })

  vim.api.nvim_create_autocmd("InsertEnter", {
    group = bgroup,
    buffer = buf,
    callback = function()
      if sess.internal_edit then
        return
      end
      update_modifiable(sess)
      local cursor = vim.api.nvim_win_get_cursor(0)
      local row0 = cursor[1] - 1
      if in_readonly_zone(sess, row0) then
        sess.lsp.pending_open_line_format = false
        vim.cmd("stopinsert")
        return
      end
      if sess.lsp.pending_open_line_format then
        sess.lsp.pending_open_line_format = false
        local ps = get_active_prompt_start(sess)
        if ps and row0 > ps then
          request_lsp_on_type_format(sess, row0, cursor[2], "\n", true)
        end
      end
    end,
  })

  -- ADR-0001: bufhidden="hide" preserves Session Buffers across in-window buffer switches
  -- (:e, gf), while WinClosed destroys the session when its last non-floating window closes.
  -- Explicit buffer destruction (:bd, :bd!, :bw) also runs cleanup_session idempotently.
  vim.api.nvim_create_autocmd({ "BufWipeout", "BufDelete" }, {
    group = bgroup,
    buffer = buf,
    callback = function()
      cleanup_session(buf)
    end,
  })
end

create_session_buffer = function(dir, open_cmd, target_win)
  local resolved_cwd = resolve_initial_cwd(dir)
  S.session_seq = S.session_seq + 1
  local seq = S.session_seq

  local buf, sess, win, is_current_win
  local prev_suppress_buf_enter = S.suppress_buf_enter
  S.suppress_buf_enter = true

  local ok, err = pcall(with_window_policy_suppressed, function()
    local old_startup_buf = nil
    if open_cmd == "bootstrap" then
      -- Always allocate a fresh scratch buffer instead of reusing startup buf 1, so any
      -- user plugin that attached VimEnter/WinResized state (e.g. alpha-nvim) to buf 1
      -- cannot draw into or hijack the initial Session Buffer under --use-user-nvim.
      old_startup_buf = vim.api.nvim_get_current_buf()
      buf = vim.api.nvim_create_buf(true, true)
      win = vim.api.nvim_get_current_win()
      vim.api.nvim_win_set_buf(win, buf)
    elseif open_cmd == "in_win" then
      win = target_win
      if not win or not vim.api.nvim_win_is_valid(win) then
        return
      end
      buf = vim.api.nvim_create_buf(true, true)
      vim.api.nvim_win_set_buf(win, buf)
    else
      buf = vim.api.nvim_create_buf(true, true)
      if open_cmd == "split" then
        vim.cmd("split")
      elseif open_cmd == "vsplit" then
        vim.cmd("vsplit")
      elseif open_cmd == "tabnew" then
        vim.cmd("tab split")
      end
      win = vim.api.nvim_get_current_win()
      vim.api.nvim_win_set_buf(win, buf)
    end
    if old_startup_buf and vim.api.nvim_buf_is_valid(old_startup_buf) then
      pcall(vim.api.nvim_buf_delete, old_startup_buf, { force = true })
    end

    is_current_win = (win == vim.api.nvim_get_current_win())

    vim.bo[buf].buftype = "nofile"
    vim.bo[buf].bufhidden = "hide"
    vim.bo[buf].swapfile = false
    vim.bo[buf].buflisted = true
    vim.bo[buf].modifiable = true
    if vim.bo[buf].shiftwidth == 8 then
      vim.bo[buf].shiftwidth = 2
      vim.bo[buf].tabstop = 2
      vim.bo[buf].softtabstop = 2
      vim.bo[buf].expandtab = true
    end
    vim.bo[buf].autoindent = false
    vim.bo[buf].formatexpr = "v:lua.vim.lsp.formatexpr()"
    pcall(vim.api.nvim_buf_set_name, buf, string.format("nvsh://session/%d", seq))

    sess = {
      buf = buf,
      seq = seq,
      cwd = resolved_cwd,
      lifecycle = "idle",
      last_exit_code = nil,
      running_cmd_id = nil,
      next_block_id = 0,
      next_cmd_id = 0,
      active_prompt_id = nil,
      stashed_prompt_draft = nil,
      blocks = {},
      blocks_by_cmd_id = {},
      exec_order = {},
      internal_edit = false,
      pending_viewport_clear = false,
      exited = false,
      destroyed = false,
      lsp = {
        client_id = nil,
        dispatchers = nil,
        next_req_id = 0,
        diag_seq = 0,
        state_gen = 0,
        last_diag_key = nil,
        last_on_type_key = nil,
        on_type_seq_by_row = {},
        applying_on_type = false,
        pending_open_line_format = false,
        pending = {},
      },
    }
    S.sessions[buf] = sess
    if is_current_win then
      S.active_session_buf = buf
      S.last_session_buf = buf
    elseif not S.last_session_buf then
      S.last_session_buf = buf
    end

    configure_session_window(win)
    sync_window_lcd_for_win(win, resolved_cwd)
    attach_session_buffer(sess)
    -- Fire FileType nvsh after nvsh applies its window defaults so user ftplugin/autocmds win.
    vim.bo[buf].filetype = "nvsh"

    with_modifiable(sess, function()
      local prompt = create_prompt_at_bottom(sess)
      refresh_prompt_prefix(sess)
      focus_prompt(sess, prompt, is_current_win)
    end, true)
  end)

  S.suppress_buf_enter = prev_suppress_buf_enter
  if not ok then
    error(err)
  end
  if not buf or not sess then
    return nil, nil
  end

  local rc_specs = normalize_rc_specs(S.user_config.shell and S.user_config.shell.rc)
  safe_rpcnotify("nvsh_session_created", buf, resolved_cwd, rc_specs)
  if is_current_win then
    safe_rpcnotify("nvsh_active_session", buf)
  end
  start_session_lsp(sess)
  emit_user_event("NvshSessionCreated", { buf = buf, cwd = resolved_cwd })
  vim.cmd("redrawstatus")
  return buf, sess
end

-- ============================================================================
-- Fold Expression, Fold Text & Statusline
-- ============================================================================

function _G.nvsh_foldexpr(lnum)
  local buf = vim.api.nvim_get_current_buf()
  local sess = S.sessions[buf]
  if not sess then
    return "0"
  end
  local row0 = lnum - 1
  local block, bs = find_block_at(sess, row0)
  if not block then
    return "0"
  end
  if block.kind == "prompt" then
    return "0"
  end
  if block.kind == "command" then
    local pair = block.cmd_id and sess.blocks_by_cmd_id[block.cmd_id]
    if pair and pair.output_block then
      if row0 == bs then
        return ">1"
      end
      return "1"
    end
    return "0"
  end
  if block.kind == "output" and block.cmd_id then
    return "1"
  end
  return "0"
end

function _G.nvsh_foldtext()
  local buf = vim.api.nvim_get_current_buf()
  local sess = S.sessions[buf]
  local start_lnum = vim.v.foldstart
  local end_lnum = vim.v.foldend
  local row0 = start_lnum - 1
  local first_line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""

  if not sess then
    return string.format("%s  [%d lines]", first_line, end_lnum - start_lnum + 1)
  end

  local block = find_block_at(sess, row0)
  local pair = block and block.cmd_id and sess.blocks_by_cmd_id[block.cmd_id]
  if not pair or not pair.meta then
    return string.format("%s  [%d lines]", first_line, end_lnum - start_lnum + 1)
  end

  local meta = pair.meta
  local out_lines = 0
  if pair.output_block and pair.output_block.has_lines then
    local os, oe = get_block_range(sess, pair.output_block)
    if os and oe then
      out_lines = oe - os + 1
    end
  end

  if meta.status == "running" then
    return string.format("%s  [%d lines · RUNNING]", first_line, out_lines)
  elseif meta.status == "backgrounded" then
    return string.format("%s  [%d lines · BG]", first_line, out_lines)
  else
    return string.format(
      "%s  [%d lines · %dms · exit:%d]",
      first_line,
      out_lines,
      meta.duration_ms or 0,
      meta.exit_code or 0
    )
  end
end

function _G.nvsh_statusline()
  local win = vim.g.statusline_winid or vim.api.nvim_get_current_win()
  local buf = vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) or vim.api.nvim_get_current_buf()
  local sess = S.sessions[buf]
  if not sess then
    return " %f %m %r "
  end

  local mode_map = {
    n = "NORMAL",
    i = "INSERT",
    v = "VISUAL",
    V = "V-LINE",
    ["\22"] = "V-BLOCK",
    c = "COMMAND",
    R = "REPLACE",
    t = "TERMINAL",
  }
  local m = vim.fn.mode(1)
  local mode_label = mode_map[m] or mode_map[m:sub(1, 1)] or m
  local parts = {
    string.format(" [%s] ", mode_label),
    string.format("#%d", sess.seq),
    sess.cwd,
  }
  if sess.lifecycle == "running" then
    table.insert(parts, "[RUNNING]")
  end
  if sess.last_exit_code ~= nil then
    table.insert(parts, string.format("exit:%d", sess.last_exit_code))
  end
  return table.concat(parts, " ")
end


local function notify_quit()
  if not S.quit_notified then
    S.quit_notified = true
    safe_rpcnotify("nvsh_quit")
  end
end

close_exited_session = function(sess)
  if not sess or sess.destroyed then
    return
  end
  local buf = sess.buf
  sess.exited = true
  local fallback_buf = nil
  for other_buf, other_sess in pairs(S.sessions) do
    if other_buf ~= buf and vim.api.nvim_buf_is_valid(other_buf) and not other_sess.exited then
      fallback_buf = other_buf
      break
    end
  end
  if not fallback_buf then
    for _, b in ipairs(vim.api.nvim_list_bufs()) do
      if b ~= buf and vim.api.nvim_buf_is_valid(b) and vim.bo[b].buflisted and b ~= S.history_buf then
        fallback_buf = b
        break
      end
    end
  end

  if not fallback_buf then
    cleanup_session(buf)
    notify_quit()
    vim.schedule(function()
      pcall(vim.cmd, "qa!")
    end)
    return
  end

  -- Switch or close any windows showing this exited session buffer before wiping it.
  with_window_policy_suppressed(function()
    for _, w in ipairs(vim.api.nvim_list_wins()) do
      if vim.api.nvim_win_is_valid(w) and vim.api.nvim_win_get_buf(w) == buf then
        if is_floating_win(w) or count_non_floating_wins() > 1 then
          pcall(vim.api.nvim_win_close, w, true)
        else
          pcall(vim.api.nvim_win_set_buf, w, fallback_buf)
        end
      end
    end
    cleanup_session(buf)
    pcall(vim.api.nvim_buf_delete, buf, { force = true })
  end)
  vim.cmd("redrawstatus")
end


local function reconcile_pending_windows()
  S.window_policy.reconcile_scheduled = false
  local pending = S.window_policy.pending_windows
  S.window_policy.pending_windows = {}

  if S.quit_notified or S.window_policy.suppress_depth > 0 then
    return
  end

  local cur_win = vim.api.nvim_get_current_win()
  local ordered = {}
  local cur_entry = nil
  for win, entry in pairs(pending) do
    if win == cur_win then
      cur_entry = { win = win, entry = entry }
    else
      table.insert(ordered, { win = win, entry = entry })
    end
  end
  if cur_entry then
    table.insert(ordered, cur_entry)
  end

  for _, item in ipairs(ordered) do
    local win = item.win
    local entry = item.entry
    if vim.api.nvim_win_is_valid(win) and not is_floating_win(win) then
      local buf = vim.api.nvim_win_get_buf(win)
      local sess = S.sessions[buf]
      if sess and find_other_non_floating_window(buf, win) ~= nil then
        -- ADR-0001: never mirror a Session Buffer across two non-floating windows.
        create_session_buffer(sess.cwd, "in_win", win)
      elseif entry.source_cwd and is_blank_unnamed_buffer(buf) then
        -- ADR-0001: blank split/tab (:vnew, :new, :tabnew) from a Session Buffer
        -- spawns a fresh independent Session Buffer inheriting the source cwd.
        local created_buf = create_session_buffer(entry.source_cwd, "in_win", win)
        if created_buf and vim.api.nvim_buf_is_valid(buf) and find_other_non_floating_window(buf, nil) == nil then
          with_window_policy_suppressed(function()
            pcall(vim.api.nvim_buf_delete, buf, { force = true })
          end)
        end
      elseif sess and win == vim.api.nvim_get_current_win() and S.active_session_buf ~= buf then
        S.active_session_buf = buf
        S.last_session_buf = buf
        configure_session_window(win)
        sync_window_lcd_for_win(win, sess.cwd)
        safe_rpcnotify("nvsh_active_session", buf)
        update_modifiable(sess)
      end
    end
  end
end

enqueue_window_reconcile = function(win, source_cwd)
  if S.quit_notified or S.window_policy.suppress_depth > 0 then
    return
  end
  if not win or not vim.api.nvim_win_is_valid(win) or is_floating_win(win) then
    return
  end
  local entry = S.window_policy.pending_windows[win]
  if not entry then
    S.window_policy.pending_windows[win] = { source_cwd = source_cwd }
  elseif source_cwd ~= nil and entry.source_cwd == nil then
    entry.source_cwd = source_cwd
  end
  if not S.window_policy.reconcile_scheduled then
    S.window_policy.reconcile_scheduled = true
    vim.schedule(reconcile_pending_windows)
  end
end


local function count_non_floating_wins_in_tab()
  local count = 0
  for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    local cfg = vim.api.nvim_win_get_config(w)
    if not cfg.relative or cfg.relative == "" then
      count = count + 1
    end
  end
  return count
end


M.cleanup_session = cleanup_session
M.attach_session_buffer = attach_session_buffer
M.create_session_buffer = create_session_buffer
M.close_exited_session = close_exited_session
M.notify_quit = notify_quit
M.reconcile_pending_windows = reconcile_pending_windows
M.enqueue_window_reconcile = enqueue_window_reconcile
M.count_non_floating_wins_in_tab = count_non_floating_wins_in_tab

return M
