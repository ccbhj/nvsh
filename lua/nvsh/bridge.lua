local S = require("nvsh.state")
local ansi = require("nvsh.ansi")
local blocks = require("nvsh.blocks")
local history = require("nvsh.history")
local lsp = require("nvsh.lsp")
local prompt = require("nvsh.prompt")
local window_policy = require("nvsh.window_policy")

local configure_session_window = S.configure_session_window
local restore_non_session_window = S.restore_non_session_window
local emit_user_event = S.emit_user_event
local find_other_non_floating_window = S.find_other_non_floating_window
local is_floating_win = S.is_floating_win
local normalize_dir = S.normalize_dir
local safe_rpcnotify = S.safe_rpcnotify
local safe_rpcrequest = S.safe_rpcrequest
local sanitize_line = S.sanitize_line
local sync_window_lcd_for_win = S.sync_window_lcd_for_win
local sync_windows_for_session_cwd = S.sync_windows_for_session_cwd
local with_window_policy_suppressed = S.with_window_policy_suppressed

local apply_line_ansi_spans = ansi.apply_line_ansi_spans

local build_exec_meta = blocks.build_exec_meta
local create_prompt_at_bottom = blocks.create_prompt_at_bottom
local find_block_at = blocks.find_block_at
local find_block_by_id = blocks.find_block_by_id
local focus_prompt = blocks.focus_prompt
local get_block_range = blocks.get_block_range
local highlight_command_block = blocks.highlight_command_block
local invoke_decorator = blocks.invoke_decorator
local insert_text_into_active_prompt = blocks.insert_text_into_active_prompt
local load_text_into_active_prompt = blocks.load_text_into_active_prompt
local refresh_prompt_prefix = blocks.refresh_prompt_prefix
local scroll_active_prompt_to_top = blocks.scroll_active_prompt_to_top
local set_block_marks = blocks.set_block_marks
local sync_active_prompt_end = blocks.sync_active_prompt_end
local update_modifiable = blocks.update_modifiable
local with_modifiable = blocks.with_modifiable

local open_history_buffer = history.open_history_buffer

local submit_text_as_new_block = prompt.submit_text_as_new_block

local get_active_prompt_start = lsp.get_active_prompt_start
local publish_lsp_diagnostics = lsp.publish_lsp_diagnostics
local reconcile_session_lsp = lsp.reconcile_session_lsp
local request_prompt_diagnostics = lsp.request_prompt_diagnostics

local cleanup_session = window_policy.cleanup_session
local close_exited_session = window_policy.close_exited_session
local create_session_buffer = window_policy.create_session_buffer
local enqueue_window_reconcile = window_policy.enqueue_window_reconcile
local notify_quit = window_policy.notify_quit

local M = {}

-- ============================================================================
-- Public Lua API for Users & Plugins (_G.nvsh)
-- ============================================================================

_G.nvsh = {}

function _G.nvsh.setup(opts)
  if type(opts) ~= "table" then
    return
  end
  if type(opts.decorate_execution) == "function" then
    S.user_config.decorate_execution = opts.decorate_execution
  elseif opts.decorate_execution == vim.NIL or opts.decorate_execution == false then
    S.user_config.decorate_execution = nil
  end
  if type(opts.statusline) == "boolean" then
    S.user_config.statusline = opts.statusline
  end
  if type(opts.lsp) == "table" then
    if type(opts.lsp.enabled) == "boolean" then
      S.user_config.lsp.enabled = opts.lsp.enabled
    end
    if type(opts.lsp.autotrigger) == "boolean" then
      S.user_config.lsp.autotrigger = opts.lsp.autotrigger
    end
    for _, sess in pairs(S.sessions) do
      reconcile_session_lsp(sess)
    end
  end
  if type(opts.shell) == "table" and opts.shell.rc ~= nil then
    if opts.shell.rc == vim.NIL then
      S.user_config.shell.rc = false
    else
      S.user_config.shell.rc = opts.shell.rc
    end
  end
end

function _G.nvsh.get_execution(buf, row0)
  local target_buf = (buf == nil or buf == 0) and vim.api.nvim_get_current_buf() or buf
  local sess = S.sessions[target_buf]
  if not sess then
    return nil
  end
  local target_row = row0
  if target_row == nil then
    if vim.api.nvim_get_current_buf() == target_buf then
      target_row = vim.api.nvim_win_get_cursor(0)[1] - 1
    else
      return nil
    end
  end
  local block = find_block_at(sess, target_row)
  if not block or not block.cmd_id then
    return nil
  end
  return build_exec_meta(sess, block.cmd_id)
end

function _G.nvsh.get_executions(buf)
  local target_buf = (buf == nil or buf == 0) and vim.api.nvim_get_current_buf() or buf
  local sess = S.sessions[target_buf]
  if not sess then
    return {}
  end
  local out = {}
  for _, cmd_id in ipairs(sess.exec_order) do
    local meta = build_exec_meta(sess, cmd_id)
    if meta then
      table.insert(out, meta)
    end
  end
  return out
end

function _G.nvsh.get_session(buf)
  local target_buf = (buf == nil or buf == 0) and vim.api.nvim_get_current_buf() or buf
  local sess = S.sessions[target_buf]
  if not sess then
    return nil
  end
  return {
    buf = sess.buf,
    seq = sess.seq,
    cwd = sess.cwd,
    lifecycle = sess.lifecycle,
    last_exit_code = sess.last_exit_code,
    running_cmd_id = sess.running_cmd_id,
    execution_count = #sess.exec_order,
    exited = sess.exited,
  }
end

local function resolve_idle_session(buf)
  local target_buf = (buf == nil or buf == 0) and vim.api.nvim_get_current_buf() or buf
  if not vim.api.nvim_buf_is_valid(target_buf) then
    return nil
  end
  local sess = S.sessions[target_buf]
  if not sess or sess.exited or sess.lifecycle ~= "idle" then
    return nil
  end
  return sess
end

function _G.nvsh.get_history()
  local ok, entries = safe_rpcrequest("nvsh_history_list")
  if not ok or type(entries) ~= "table" then
    return {}
  end
  return entries
end

function _G.nvsh.set_prompt(text, opts)
  if type(text) ~= "string" then
    return false
  end
  opts = type(opts) == "table" and opts or {}
  local sess = resolve_idle_session(opts.buf)
  if not sess then
    return false
  end
  load_text_into_active_prompt(sess, text, opts.enter_insert == true)
  return true
end

function _G.nvsh.insert_prompt(text, opts)
  if type(text) ~= "string" then
    return false
  end
  opts = type(opts) == "table" and opts or {}
  local sess = resolve_idle_session(opts.buf)
  if not sess then
    return false
  end
  return insert_text_into_active_prompt(sess, text, opts.row, opts.col, opts.enter_insert == true)
end

function _G.nvsh.submit(command, opts)
  if type(command) ~= "string" or vim.trim(command) == "" then
    return false
  end
  opts = type(opts) == "table" and opts or {}
  local sess = resolve_idle_session(opts.buf)
  if not sess then
    return false
  end
  local stdin_input = type(opts.stdin) == "string" and opts.stdin or nil
  submit_text_as_new_block(sess, command, stdin_input, nil)
  return true
end

-- ============================================================================
-- Rust NvimClient Bridge API (_G.nvsh_bridge)
-- ============================================================================

_G.nvsh_bridge = {}


function _G.nvsh_bridge.append_output(buf, cmd_id, lines, rewind_lines)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  local pair = sess.blocks_by_cmd_id[cmd_id]
  if not pair or not pair.output_block then
    return
  end
  if type(lines) ~= "table" or #lines == 0 then
    return
  end
  if sess.lsp then
    sess.lsp.state_gen = (sess.lsp.state_gen or 0) + 1
  end

  local out_block = pair.output_block
  local s, e = get_block_range(sess, out_block)
  if not s then
    return
  end

  local texts = {}
  for i, item in ipairs(lines) do
    texts[i] = sanitize_line(type(item) == "table" and item[1] or item)
  end

  local is_foreground_in_cur_win = (vim.api.nvim_get_current_buf() == buf and sess.running_cmd_id == cmd_id)
  local follow_cursor = false
  if is_foreground_in_cur_win then
    local cur_row = vim.api.nvim_win_get_cursor(0)[1] - 1
    follow_cursor = (cur_row >= s and cur_row <= e + 1)
  end

  with_modifiable(sess, function()
    local rewind = (type(rewind_lines) == "number" and rewind_lines > 0 and out_block.has_lines)
      and math.min(math.floor(rewind_lines), e - s + 1)
      or 0
    local base_row
    local new_end
    if rewind > 0 then
      base_row = e - rewind + 1
      new_end = base_row + #texts - 1
      out_block.pending_range = { s, new_end }
      vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, base_row, e + 1)
      vim.api.nvim_buf_set_lines(buf, base_row, e + 1, false, texts)
    elseif not out_block.has_lines then
      base_row = s
      new_end = base_row + #texts - 1
      out_block.pending_range = { s, new_end }
      vim.api.nvim_buf_set_lines(buf, s, s + 1, false, texts)
      out_block.has_lines = true
    else
      base_row = e + 1
      new_end = base_row + #texts - 1
      out_block.pending_range = { s, new_end }
      vim.api.nvim_buf_set_lines(buf, e + 1, e + 1, false, texts)
    end
    out_block.pending_range = nil
    set_block_marks(sess, out_block, s, new_end)
    apply_line_ansi_spans(buf, base_row, texts, lines)

    if follow_cursor then
      vim.api.nvim_win_set_cursor(0, { new_end + 1, 0 })
    end
  end, false)
end

function _G.nvsh_bridge.insert_rc_output(buf, label, lines)
  local sess = S.sessions[buf]
  if not sess or sess.destroyed or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if type(lines) ~= "table" or #lines == 0 then
    return
  end
  if sess.lsp then
    sess.lsp.state_gen = (sess.lsp.state_gen or 0) + 1
  end

  local clean_label = sanitize_line((type(label) == "string" and label ~= "") and label or "rc")
  local texts = {}
  local combined = { "$ " .. clean_label }
  for i, item in ipairs(lines) do
    local text = sanitize_line(type(item) == "table" and item[1] or item)
    texts[i] = text
    combined[i + 1] = text
  end

  if sess.lifecycle == "idle" and sess.active_prompt_id then
    sync_active_prompt_end(sess)
  end

  local old_ap = sess.active_prompt_id and find_block_by_id(sess, sess.active_prompt_id) or nil
  local old_ps, old_pe = nil, nil
  if old_ap then
    old_ps, old_pe = get_block_range(sess, old_ap)
  end

  local win_cursors = {}
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
      local cur = vim.api.nvim_win_get_cursor(win)
      local old_row0 = cur[1] - 1
      local was_in_prompt = (old_ps ~= nil and old_pe ~= nil and old_row0 >= old_ps and old_row0 <= old_pe)
      local closed_folds = {}
      vim.api.nvim_win_call(win, function()
        for _, block in ipairs(sess.blocks) do
          if block.kind == "command" then
            local bs = get_block_range(sess, block)
            if bs and vim.fn.foldclosed(bs + 1) == bs + 1 then
              table.insert(closed_folds, bs + 1)
            end
          end
        end
      end)
      win_cursors[win] = {
        was_in_prompt = was_in_prompt,
        old_row0 = old_row0,
        rel_row = was_in_prompt and (old_row0 - old_ps) or nil,
        col = cur[2],
        closed_folds = closed_folds,
      }
    end
  end

  sess.next_cmd_id = sess.next_cmd_id + 1
  local cmd_id = sess.next_cmd_id

  with_modifiable(sess, function()
    sess.next_block_id = sess.next_block_id + 1
    local cmd_block = {
      id = sess.next_block_id,
      kind = "command",
      cmd_id = cmd_id,
      pending_range = { 0, 0 },
    }
    sess.next_block_id = sess.next_block_id + 1
    local out_block = {
      id = sess.next_block_id,
      kind = "output",
      cmd_id = cmd_id,
      has_lines = true,
      pending_range = { 1, #texts },
    }

    table.insert(sess.blocks, 1, cmd_block)
    table.insert(sess.blocks, 2, out_block)
    table.insert(sess.exec_order, 1, cmd_id)
    sess.blocks_by_cmd_id[cmd_id] = {
      cmd_block = cmd_block,
      output_block = out_block,
      meta = {
        cmd_id = cmd_id,
        command = clean_label,
        stdin_input = nil,
        status = "finished",
        exit_code = 0,
        duration_ms = 0,
        cwd = sess.cwd,
      },
    }

    vim.api.nvim_buf_set_lines(buf, 0, 0, false, combined)
    cmd_block.pending_range = nil
    out_block.pending_range = nil
    set_block_marks(sess, cmd_block, 0, 0)
    set_block_marks(sess, out_block, 1, #texts)
    highlight_command_block(sess, cmd_block)
    apply_line_ansi_spans(buf, 1, texts, lines)

    local max_row = math.max(0, vim.api.nvim_buf_line_count(buf) - 1)
    local ap = sess.active_prompt_id and find_block_by_id(sess, sess.active_prompt_id) or nil
    local new_ps, new_pe = nil, nil
    if ap then
      new_ps, new_pe = get_block_range(sess, ap)
      if new_ps and new_pe then
        new_ps = math.min(new_ps, max_row)
        new_pe = math.min(new_pe, max_row)
      end
    end

    for _, win in ipairs(vim.api.nvim_list_wins()) do
      if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
        local saved = win_cursors[win]
        if new_ps and new_pe then
          local target_row0, target_col
          if saved and saved.was_in_prompt and saved.rel_row ~= nil then
            target_row0 = math.min(new_ps + saved.rel_row, new_pe)
            local target_line = vim.api.nvim_buf_get_lines(buf, target_row0, target_row0 + 1, false)[1] or ""
            target_col = math.max(0, math.min(saved.col, #target_line))
            saved.target_row0 = target_row0
            saved.target_col = target_col
            saved.at_or_past_eol = (saved.col >= #target_line)
          else
            target_row0 = new_pe
            local target_line = vim.api.nvim_buf_get_lines(buf, target_row0, target_row0 + 1, false)[1] or ""
            target_col = #target_line
            if saved then
              saved.target_row0 = target_row0
              saved.target_col = target_col
              saved.at_or_past_eol = true
            end
          end
          pcall(vim.api.nvim_win_set_cursor, win, { target_row0 + 1, target_col })
        elseif saved then
          local target_row0 = math.min(saved.old_row0 + #combined, max_row)
          local target_line = vim.api.nvim_buf_get_lines(buf, target_row0, target_row0 + 1, false)[1] or ""
          local target_col = math.max(0, math.min(saved.col, #target_line))
          saved.target_row0 = target_row0
          saved.target_col = target_col
          pcall(vim.api.nvim_win_set_cursor, win, { target_row0 + 1, target_col })
        end
      end
    end
  end, false)

  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
      local saved = win_cursors[win]
      vim.api.nvim_win_call(win, function()
        -- Force foldexpr recomputation even when Neovim is currently in Insert Mode
        -- (foldUpdate defers expr folds during MODE_INSERT until normal/zX).
        pcall(vim.cmd, "silent! normal! zX")
        pcall(vim.cmd, "1foldclose")
        if saved and saved.closed_folds then
          for _, old_lnum in ipairs(saved.closed_folds) do
            pcall(vim.cmd, string.format("%dfoldclose", old_lnum + #combined))
          end
        end
        if saved and saved.target_row0 ~= nil and saved.target_col ~= nil then
          pcall(vim.api.nvim_win_set_cursor, win, { saved.target_row0 + 1, saved.target_col })
        end
      end)
    end
  end

  if sess.lifecycle == "idle" and sess.active_prompt_id then
    if vim.api.nvim_get_current_buf() == buf then
      local cur_win = vim.api.nvim_get_current_win()
      local saved = win_cursors[cur_win]
      update_modifiable(sess)
      if not saved or not saved.was_in_prompt or saved.at_or_past_eol then
        vim.cmd("startinsert!")
      else
        vim.cmd("startinsert")
      end
    end
    request_prompt_diagnostics(sess, true)
  end

  invoke_decorator(sess, cmd_id)
  vim.cmd("redrawstatus")
end


function _G.nvsh_bridge.finish_command(buf, cmd_id, exit_code, duration_ms, cwd, exited_shell)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end

  sess.last_exit_code = exit_code
  if sess.lsp then
    sess.lsp.state_gen = (sess.lsp.state_gen or 0) + 1
  end
  local cwd_changed = false
  if type(cwd) == "string" and cwd ~= "" and cwd ~= sess.cwd then
    sess.cwd = cwd
    cwd_changed = true
  end

  if sess.running_cmd_id == cmd_id then
    sess.running_cmd_id = nil
    sess.lifecycle = "idle"
  end

  local pair = sess.blocks_by_cmd_id[cmd_id]
  if pair and pair.meta then
    if pair.meta.status ~= "backgrounded" then
      pair.meta.status = "finished"
    end
    pair.meta.exit_code = exit_code
    pair.meta.duration_ms = duration_ms
    pair.meta.cwd = sess.cwd
  end

  if cwd_changed then
    sync_windows_for_session_cwd(buf, sess.cwd)
    emit_user_event("NvshCwdChanged", { buf = buf, cwd = sess.cwd })
  end

  invoke_decorator(sess, cmd_id)
  emit_user_event("NvshCommandFinished", {
    buf = buf,
    cmd_id = cmd_id,
    exit_code = exit_code,
    duration_ms = duration_ms,
    cwd = sess.cwd,
  })

  if exited_shell then
    close_exited_session(sess)
    return
  end

  local prompt = nil
  with_modifiable(sess, function()
    if pair and pair.output_block and not pair.output_block.has_lines then
      local s, e = get_block_range(sess, pair.output_block)
      if s and e == s and (vim.api.nvim_buf_get_lines(buf, s, s + 1, false)[1] or "") == "" then
        set_block_marks(sess, pair.output_block, s, s)
      end
    end

    if not sess.active_prompt_id then
      local draft = sess.stashed_prompt_draft
      sess.stashed_prompt_draft = nil
      prompt = create_prompt_at_bottom(sess, draft)
    else
      prompt = find_block_by_id(sess, sess.active_prompt_id)
    end
  end, true)

  if sess.pending_viewport_clear then
    sess.pending_viewport_clear = false
    scroll_active_prompt_to_top(sess)
  end
  if prompt then
    focus_prompt(sess, prompt, true)
  end

  request_prompt_diagnostics(sess, false)
  if sess.lsp and sess.lsp.client_id then
    pcall(vim.lsp.semantic_tokens.force_refresh, buf)
  end
  vim.cmd("redrawstatus")
end

function _G.nvsh_bridge.mark_backgrounded(buf, cmd_id)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end

  local pair = sess.blocks_by_cmd_id[cmd_id]
  if pair and pair.meta then
    pair.meta.status = "backgrounded"
  end

  if sess.running_cmd_id == cmd_id then
    sess.running_cmd_id = nil
    sess.lifecycle = "idle"
  end

  local prompt = nil
  with_modifiable(sess, function()
    if not sess.active_prompt_id then
      local draft = sess.stashed_prompt_draft
      sess.stashed_prompt_draft = nil
      prompt = create_prompt_at_bottom(sess, draft)
    else
      prompt = find_block_by_id(sess, sess.active_prompt_id)
    end
  end, true)

  if sess.pending_viewport_clear then
    sess.pending_viewport_clear = false
    scroll_active_prompt_to_top(sess)
  end
  if prompt then
    focus_prompt(sess, prompt, true)
  end

  request_prompt_diagnostics(sess, false)
  if sess.lsp and sess.lsp.client_id then
    pcall(vim.lsp.semantic_tokens.force_refresh, buf)
  end
  invoke_decorator(sess, cmd_id)
  emit_user_event("NvshJobBackgrounded", { buf = buf, cmd_id = cmd_id })
  vim.cmd("redrawstatus")
end

-- Viewport Clear: scroll Active Prompt to top of window without deleting any Executions.
function _G.nvsh_bridge.viewport_clear(buf)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if sess.lifecycle == "running" or not sess.active_prompt_id then
    sess.pending_viewport_clear = true
    return
  end
  scroll_active_prompt_to_top(sess)
end

function _G.nvsh_bridge.set_session_cwd(buf, cwd)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if type(cwd) ~= "string" or cwd == "" or cwd == sess.cwd then
    return
  end
  sess.cwd = cwd
  if sess.lsp then
    sess.lsp.state_gen = (sess.lsp.state_gen or 0) + 1
  end
  sync_windows_for_session_cwd(buf, cwd)
  if sess.lifecycle == "idle" then
    request_prompt_diagnostics(sess, false)
  end
  emit_user_event("NvshCwdChanged", { buf = buf, cwd = cwd })
  vim.cmd("redrawstatus")
end

function _G.nvsh_bridge.set_prompt(buf, pre_lines, prefix, continuation)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if prefix == nil or prefix == vim.NIL then
    sess.prompt_pre_lines = nil
    sess.prompt_prefix = nil
  else
    sess.prompt_pre_lines = (type(pre_lines) == "table" and pre_lines) or {}
    sess.prompt_prefix = prefix
  end
  if continuation == nil or continuation == vim.NIL then
    sess.prompt_continuation = nil
  else
    sess.prompt_continuation = continuation
  end
  sess.prompt_version = (sess.prompt_version or 0) + 1
  refresh_prompt_prefix(sess)
  vim.cmd("redrawstatus")
end

function _G.nvsh_bridge.lsp_response(session_id, req_id, kind, payload)
  local sess = S.sessions[session_id]
  if not sess or sess.destroyed or not vim.api.nvim_buf_is_valid(sess.buf) then
    return
  end
  local entry = sess.lsp.pending[req_id]
  if not entry then
    return
  end
  sess.lsp.pending[req_id] = nil

  if kind == "complete" then
    local lsp_items = {}
    local has_path_item = false
    if sess.lifecycle == "idle" and sess.active_prompt_id == entry.ap_id and type(payload) == "table" then
      local ps = get_active_prompt_start(sess) or entry.ps
      for _, item in ipairs(payload) do
        if type(item) == "table" and type(item.label) == "string" then
          local rel_line = tonumber(item.line) or 0
          local item_line = ps + rel_line
          local start_col = math.max(0, tonumber(item.startCol) or 0)
          local end_col = math.max(start_col, tonumber(item.endCol) or start_col)
          local detail = (type(item.detail) == "string" and item.detail ~= "") and item.detail or nil
          local insert_text = type(item.insertText) == "string" and item.insertText or item.label
          local kind_num = tonumber(item.kind) or 1
          if kind_num == 17 or kind_num == 19 then
            has_path_item = true
          end
          local lsp_item = {
            label = item.label,
            kind = kind_num,
            detail = detail,
            textEdit = {
              newText = insert_text,
              range = {
                start = { line = item_line, character = start_col },
                ["end"] = { line = item_line, character = end_col },
              },
            },
          }
          -- Ensure Neovim's client-side prefix filter accepts server-filtered path/env edits
          -- when label differs from the typed prefix (e.g. label="HOME", insertText="$HOME").
          local cur_line = vim.api.nvim_buf_get_lines(sess.buf, item_line, item_line + 1, false)[1] or ""
          local typed = cur_line:sub(start_col + 1, end_col)
          if typed ~= "" and not vim.startswith(item.label:lower(), typed:lower()) then
            if vim.startswith(insert_text:lower(), typed:lower()) then
              lsp_item.filterText = insert_text
            else
              lsp_item.filterText = typed
            end
          end
          table.insert(lsp_items, lsp_item)
        end
      end
    end
    local is_incomplete = (#lsp_items >= 200) or has_path_item
    if entry.callback then
      pcall(entry.callback, nil, { isIncomplete = is_incomplete, items = lsp_items }, req_id)
    end
    if entry.notify_reply then
      pcall(entry.notify_reply, req_id)
    end
  elseif kind == "hover" then
    if
      sess.lifecycle == "idle"
      and sess.active_prompt_id == entry.ap_id
      and type(payload) == "table"
      and type(payload.markdown) == "string"
      and payload.markdown ~= ""
    then
      local ps = get_active_prompt_start(sess) or entry.ps
      local sl = ps + (tonumber(payload.startLine) or 0)
      local sc = math.max(0, tonumber(payload.startCol) or 0)
      local el = ps + (tonumber(payload.endLine) or (tonumber(payload.startLine) or 0))
      local ec = math.max(0, tonumber(payload.endCol) or sc)
      if entry.callback then
        pcall(entry.callback, nil, {
          contents = { kind = "markdown", value = payload.markdown },
          range = {
            start = { line = sl, character = sc },
            ["end"] = { line = el, character = ec },
          },
        }, req_id)
      end
    else
      if entry.callback then
        pcall(entry.callback, nil, nil, req_id)
      end
    end
    if entry.notify_reply then
      pcall(entry.notify_reply, req_id)
    end
  elseif kind == "diagnose" then
    if
      entry.diag_seq ~= sess.lsp.diag_seq
      or sess.lifecycle ~= "idle"
      or sess.active_prompt_id ~= entry.ap_id
    then
      return
    end
    local ps = get_active_prompt_start(sess) or entry.ps
    local mapped = {}
    if type(payload) == "table" then
      for _, d in ipairs(payload) do
        if type(d) == "table" and type(d.message) == "string" then
          local sl = ps + (tonumber(d.startLine) or 0)
          local sc = math.max(0, tonumber(d.startCol) or 0)
          local el = ps + (tonumber(d.endLine) or (tonumber(d.startLine) or 0))
          local ec = math.max(0, tonumber(d.endCol) or sc)
          table.insert(mapped, {
            range = {
              start = { line = sl, character = sc },
              ["end"] = { line = el, character = ec },
            },
            severity = tonumber(d.severity) or 1,
            message = d.message,
            source = type(d.source) == "string" and d.source or "nvsh",
          })
        end
      end
    end
    publish_lsp_diagnostics(sess, mapped)
  elseif kind == "edits" then
    local lsp_edits = {}
    if
      sess.lifecycle == "idle"
      and sess.active_prompt_id == entry.ap_id
      and vim.api.nvim_buf_get_changedtick(sess.buf) == entry.req_tick
      and type(payload) == "table"
    then
      local ps = get_active_prompt_start(sess) or entry.ps
      for _, edit in ipairs(payload) do
        if type(edit) == "table" then
          local sl = ps + (tonumber(edit.startLine) or 0)
          local sc = math.max(0, tonumber(edit.startCol) or 0)
          local el = ps + (tonumber(edit.endLine) or (tonumber(edit.startLine) or 0))
          local ec = math.max(0, tonumber(edit.endCol) or sc)
          if
            (not entry.range_start or sl >= entry.range_start)
            and (not entry.range_end or el <= entry.range_end)
          then
            table.insert(lsp_edits, {
              range = {
                start = { line = sl, character = sc },
                ["end"] = { line = el, character = ec },
              },
              newText = type(edit.newText) == "string" and edit.newText or "",
            })
          end
        end
      end
    end
    if entry.callback then
      pcall(entry.callback, nil, lsp_edits, req_id)
    end
    if entry.notify_reply then
      pcall(entry.notify_reply, req_id)
    end
  elseif kind == "semantic_tokens" then
    local data = {}
    if
      sess.lifecycle == "idle"
      and sess.active_prompt_id == entry.ap_id
      and vim.api.nvim_buf_get_changedtick(sess.buf) == entry.req_tick
      and type(payload) == "table"
    then
      sess.lsp.last_semantic_tokens = {
        ap_id = entry.ap_id,
        tick = entry.req_tick,
        tokens = payload,
      }
      local ps = get_active_prompt_start(sess) or entry.ps
      local prev_line = 0
      local prev_col = 0
      for _, tok in ipairs(payload) do
        if type(tok) == "table" then
          local rel_line = tonumber(tok[1]) or 0
          local start_col = math.max(0, tonumber(tok[2]) or 0)
          local length = math.max(0, tonumber(tok[3]) or 0)
          local tok_type = math.max(0, tonumber(tok[4]) or 0)
          local tok_mods = math.max(0, tonumber(tok[5]) or 0)
          if length > 0 then
            local abs_line = ps + rel_line
            local delta_line = abs_line - prev_line
            local delta_start = (delta_line == 0) and (start_col - prev_col) or start_col
            if delta_line >= 0 and delta_start >= 0 then
              data[#data + 1] = delta_line
              data[#data + 1] = delta_start
              data[#data + 1] = length
              data[#data + 1] = tok_type
              data[#data + 1] = tok_mods
              prev_line = abs_line
              prev_col = start_col
            end
          end
        end
      end
    end
    if entry.callback then
      pcall(entry.callback, nil, { data = data }, req_id)
    end
    if entry.notify_reply then
      pcall(entry.notify_reply, req_id)
    end
  end
end

function _G.nvsh_bridge.emit_passthrough_event(buf, entered)
  if entered then
    emit_user_event("NvshPassthroughEnter", { buf = buf })
  else
    emit_user_event("NvshPassthroughLeave", { buf = buf })
  end
end

function _G.nvsh_bridge.insert_snapshot(buf, lines)
  local sess = S.sessions[buf]
  if not sess or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if type(lines) ~= "table" or #lines == 0 then
    return
  end
  if sess.lsp then
    sess.lsp.state_gen = (sess.lsp.state_gen or 0) + 1
  end

  local clean = {}
  for i, line in ipairs(lines) do
    clean[i] = sanitize_line(line)
  end

  with_modifiable(sess, function()
    local target_block = nil
    if sess.running_cmd_id then
      local pair = sess.blocks_by_cmd_id[sess.running_cmd_id]
      if pair then
        target_block = pair.output_block
      end
    end

    if target_block then
      local s, e = get_block_range(sess, target_block)
      if s then
        if not target_block.has_lines then
          vim.api.nvim_buf_set_lines(buf, s, s + 1, false, clean)
          target_block.has_lines = true
          set_block_marks(sess, target_block, s, s + #clean - 1)
        else
          vim.api.nvim_buf_set_lines(buf, e + 1, e + 1, false, clean)
          set_block_marks(sess, target_block, s, e + #clean)
        end
        return
      end
    end

    local insert_row = vim.api.nvim_buf_line_count(buf)
    local ap_block = nil
    local ap_idx = nil
    local aps, ape = nil, nil
    if sess.active_prompt_id then
      ap_block, ap_idx = find_block_by_id(sess, sess.active_prompt_id)
      if ap_block then
        aps, ape = get_block_range(sess, ap_block)
        if aps then
          insert_row = aps
        end
      end
    end
    vim.api.nvim_buf_set_lines(buf, insert_row, insert_row, false, clean)
    sess.next_block_id = sess.next_block_id + 1
    local snap_block = {
      id = sess.next_block_id,
      kind = "output",
      cmd_id = nil,
      has_lines = true,
    }
    set_block_marks(sess, snap_block, insert_row, insert_row + #clean - 1)
    if ap_block and ap_idx and aps and ape then
      set_block_marks(sess, ap_block, aps + #clean, ape + #clean)
      refresh_prompt_prefix(sess)
      table.insert(sess.blocks, ap_idx, snap_block)
    else
      table.insert(sess.blocks, snap_block)
    end
  end, false)
end


function M.setup(chan_id, initial_cwd)
  S.init(chan_id, initial_cwd)

-- ============================================================================
-- Global Commands & Autocmds
-- ============================================================================

vim.api.nvim_create_user_command("NvshNew", function(opts)
  create_session_buffer(opts.args, "current")
end, { nargs = "?", complete = "dir" })

vim.api.nvim_create_user_command("NvshSplit", function(opts)
  create_session_buffer(opts.args, "split")
end, { nargs = "?", complete = "dir" })

vim.api.nvim_create_user_command("NvshVsplit", function(opts)
  create_session_buffer(opts.args, "vsplit")
end, { nargs = "?", complete = "dir" })

vim.api.nvim_create_user_command("NvshTabnew", function(opts)
  create_session_buffer(opts.args, "tabnew")
end, { nargs = "?", complete = "dir" })

vim.api.nvim_create_user_command("NvshDetach", function(opts)
  create_session_buffer(opts.args, "split")
end, { nargs = "?", complete = "dir" })

vim.api.nvim_create_user_command("NvshHistory", function()
  open_history_buffer()
end, {})


vim.api.nvim_create_autocmd("WinNew", {
  group = S.main_group,
  callback = function()
    if S.quit_notified or S.window_policy.suppress_depth > 0 then
      return
    end
    local win = vim.api.nvim_get_current_win()
    if is_floating_win(win) then
      return
    end
    local buf = vim.api.nvim_win_get_buf(win)
    local sess = S.sessions[buf]
    enqueue_window_reconcile(win, sess and sess.cwd or nil)
  end,
})

vim.api.nvim_create_autocmd("BufEnter", {
  group = S.main_group,
  callback = function(ev)
    if S.suppress_buf_enter then
      return
    end
    local b = ev.buf
    local sess = S.sessions[b]
    if sess then
      local win = vim.api.nvim_get_current_win()
      if
        S.window_policy.suppress_depth == 0
        and not is_floating_win(win)
        and find_other_non_floating_window(b, win) ~= nil
      then
        enqueue_window_reconcile(win, nil)
        return
      end
      S.active_session_buf = b
      S.last_session_buf = b
      configure_session_window(win)
      sync_window_lcd_for_win(win, sess.cwd)
      safe_rpcnotify("nvsh_active_session", b)
      update_modifiable(sess)
    else
      local win = vim.api.nvim_get_current_win()
      if not is_floating_win(win) then
        restore_non_session_window(win)
      end
      if S.active_session_buf ~= nil then
        S.active_session_buf = nil
        safe_rpcnotify("nvsh_active_session", vim.NIL)
      end
    end
  end,
})

vim.api.nvim_create_autocmd("BufWinEnter", {
  group = S.main_group,
  callback = function(ev)
    local sess = S.sessions[ev.buf]
    local win = vim.api.nvim_get_current_win()
    if not sess then
      if not is_floating_win(win) then
        restore_non_session_window(win)
      end
      return
    end
    if
      S.window_policy.suppress_depth == 0
      and not is_floating_win(win)
      and find_other_non_floating_window(ev.buf, win) ~= nil
    then
      enqueue_window_reconcile(win, nil)
      return
    end
    configure_session_window(win)
    sync_window_lcd_for_win(win, sess.cwd)
  end,
})

vim.api.nvim_create_autocmd("WinClosed", {
  group = S.main_group,
  callback = function(ev)
    local closed_win = tonumber(ev.match)
    if closed_win then
      S.window_policy.pending_windows[closed_win] = nil
    end
    if S.quit_notified or S.window_policy.suppress_depth > 0 then
      return
    end
    if not closed_win or is_floating_win(closed_win) then
      return
    end
    local buf = ev.buf
    if (not buf or buf == 0) and vim.api.nvim_win_is_valid(closed_win) then
      buf = vim.api.nvim_win_get_buf(closed_win)
    end
    local sess = buf and S.sessions[buf] or nil
    if not sess or sess.destroyed or sess.exited then
      return
    end
    if find_other_non_floating_window(buf, closed_win) ~= nil then
      return
    end
    cleanup_session(buf)
    vim.schedule(function()
      if not S.quit_notified and vim.api.nvim_buf_is_valid(buf) and not S.sessions[buf] then
        with_window_policy_suppressed(function()
          pcall(vim.api.nvim_buf_delete, buf, { force = true })
        end)
      end
    end)
  end,
})

vim.api.nvim_create_autocmd("DirChanged", {
  group = S.main_group,
  callback = function(ev)
    if S.internal_dir_change then
      return
    end
    local b = vim.api.nvim_get_current_buf()
    local sess = S.sessions[b]
    if not sess then
      return
    end
    local new_cwd = (vim.v.event and vim.v.event.cwd)
      or ((ev.file and ev.file ~= "") and ev.file)
      or vim.fn.getcwd(0)
    new_cwd = normalize_dir(new_cwd)
    if new_cwd and new_cwd ~= "" and new_cwd ~= sess.cwd then
      sess.cwd = new_cwd
      safe_rpcnotify("nvsh_host_cwd", b, new_cwd)
      if sess.lifecycle == "idle" then
        request_prompt_diagnostics(sess, false)
      end
      emit_user_event("NvshCwdChanged", { buf = b, cwd = new_cwd })
      vim.cmd("redrawstatus")
    end
  end,
})


-- Only fire nvsh_quit on VimLeavePre so Neovim's E37/E162 checks complete first
-- (both QuitPre and ExitPre fire before E37/E162 in Neovim).
vim.api.nvim_create_autocmd("VimLeavePre", {
  group = S.main_group,
  callback = notify_quit,
})

-- Apply declarative config set in ~/.config/nvsh/init.lua before Session 1 boots.
if type(vim.g.nvsh_config) == "table" then
  _G.nvsh.setup(vim.g.nvsh_config)
end
if type(_G.nvsh_config) == "table" then
  _G.nvsh.setup(_G.nvsh_config)
end

-- Report initial Normal transparency so ext_linegrid fallback rgb_bg=0 never hides terminal bg.
ansi.sync_transparent_bg()

-- Bootstrap the initial Session Buffer
local initial_buf, initial_sess = create_session_buffer(S.initial_cwd, "bootstrap")

local function restore_initial_session_if_hijacked(cur)
  if not vim.api.nvim_buf_is_valid(initial_buf) or not S.sessions[initial_buf] then
    return
  end
  if not vim.api.nvim_buf_is_valid(cur) or S.sessions[cur] then
    return
  end
  local is_blank_unnamed = vim.api.nvim_buf_get_name(cur) == ""
    and vim.api.nvim_buf_line_count(cur) == 1
    and (vim.api.nvim_buf_get_lines(cur, 0, 1, false)[1] or "") == ""
  if not is_blank_unnamed then
    return
  end
  if vim.api.nvim_get_current_buf() == cur then
    vim.api.nvim_set_current_buf(initial_buf)
    configure_session_window(vim.api.nvim_get_current_win())
    local ap = find_block_by_id(initial_sess, initial_sess.active_prompt_id)
    if ap then
      focus_prompt(initial_sess, ap, true)
    end
  end
end

vim.api.nvim_create_autocmd({ "VimEnter", "UIEnter" }, {
  group = S.main_group,
  callback = function()
    vim.schedule(function()
      restore_initial_session_if_hijacked(vim.api.nvim_get_current_buf())
    end)
  end,
})

end

return M
