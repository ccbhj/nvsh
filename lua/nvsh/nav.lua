local S = require("nvsh.state")
local blocks = require("nvsh.blocks")
local lsp = require("nvsh.lsp")
local prompt = require("nvsh.prompt")

local safe_rpcnotify = S.safe_rpcnotify
local with_window_policy_suppressed = S.with_window_policy_suppressed

local create_prompt_at_bottom = blocks.create_prompt_at_bottom
local find_block_at = blocks.find_block_at
local focus_prompt = blocks.focus_prompt
local get_block_range = blocks.get_block_range
local refresh_prompt_prefix = blocks.refresh_prompt_prefix
local with_modifiable = blocks.with_modifiable

local clear_lsp_diagnostics = lsp.clear_lsp_diagnostics
local submit_text_as_new_block = prompt.submit_text_as_new_block

local M = {}

-- ============================================================================
-- Navigation & Shell Text Objects
-- ============================================================================

local function jump_command_header(sess, direction)
  local row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
  local headers = {}
  for _, block in ipairs(sess.blocks) do
    if block.kind == "command" then
      local s = get_block_range(sess, block)
      if s then
        table.insert(headers, s)
      end
    end
  end
  if #headers == 0 then
    return
  end

  local count = vim.v.count1
  local target = nil
  if direction < 0 then
    local found = 0
    for i = #headers, 1, -1 do
      if headers[i] < row0 then
        target = headers[i]
        found = found + 1
        if found >= count then
          break
        end
      end
    end
  else
    local found = 0
    for i = 1, #headers do
      if headers[i] > row0 then
        target = headers[i]
        found = found + 1
        if found >= count then
          break
        end
      end
    end
  end

  if target ~= nil then
    vim.cmd("normal! m'")
    vim.api.nvim_win_set_cursor(0, { target + 1, 0 })
  end
end

local function exit_visual_if_active()
  local mode = vim.fn.mode()
  if mode == "v" or mode == "V" or mode == "\22" then
    vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Esc>", true, false, true), "nx", false)
  end
end

local function select_linewise(start_row0, end_row0)
  exit_visual_if_active()
  vim.api.nvim_win_set_cursor(0, { start_row0 + 1, 0 })
  vim.cmd("normal! V")
  if end_row0 > start_row0 then
    vim.api.nvim_win_set_cursor(0, { end_row0 + 1, 0 })
  end
end

local function select_charwise(start_row0, start_col0, end_row0, end_col0)
  exit_visual_if_active()
  vim.api.nvim_win_set_cursor(0, { start_row0 + 1, start_col0 })
  vim.cmd("normal! v")
  vim.api.nvim_win_set_cursor(0, { end_row0 + 1, end_col0 })
end

local function find_target_output_block(sess)
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local block = find_block_at(sess, row)
  if block then
    if block.kind == "output" then
      return block
    elseif block.kind == "command" and block.cmd_id then
      local pair = sess.blocks_by_cmd_id[block.cmd_id]
      if pair and pair.output_block then
        return pair.output_block
      end
    end
  end

  local best = nil
  for _, b in ipairs(sess.blocks) do
    if b.kind == "output" then
      local s = get_block_range(sess, b)
      if s and s <= row then
        best = b
      elseif not best then
        best = b
      end
    end
  end
  return best
end

local function find_target_command_block(sess)
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local block = find_block_at(sess, row)
  if block then
    if block.kind == "command" or block.kind == "prompt" then
      return block
    elseif block.kind == "output" and block.cmd_id then
      local pair = sess.blocks_by_cmd_id[block.cmd_id]
      if pair and pair.cmd_block then
        return pair.cmd_block
      end
    end
  end

  local best = nil
  for _, b in ipairs(sess.blocks) do
    if b.kind == "command" then
      local s = get_block_range(sess, b)
      if s and s <= row then
        best = b
      elseif not best then
        best = b
      end
    end
  end
  return best
end

local function select_output_textobj(sess, around)
  local out_block = find_target_output_block(sess)
  if not out_block then
    return
  end
  local s, e = get_block_range(sess, out_block)
  if not s then
    return
  end
  if around and out_block.cmd_id then
    local pair = sess.blocks_by_cmd_id[out_block.cmd_id]
    if pair and pair.cmd_block then
      local cs = get_block_range(sess, pair.cmd_block)
      if cs then
        s = math.min(s, cs)
      end
    end
  end
  select_linewise(s, e)
end

local function select_command_textobj(sess, around)
  local cmd_block = find_target_command_block(sess)
  if not cmd_block then
    return
  end
  local s, e = get_block_range(sess, cmd_block)
  if not s then
    return
  end
  if around then
    select_linewise(s, e)
    return
  end

  local first_line = vim.api.nvim_buf_get_lines(sess.buf, s, s + 1, false)[1] or ""
  local last_line = vim.api.nvim_buf_get_lines(sess.buf, e, e + 1, false)[1] or ""
  local start_col = (cmd_block.kind == "command" and cmd_block.prompt_snapshot == nil and first_line:sub(1, 2) == "$ ") and 2 or 0
  if s == e then
    if #first_line <= start_col then
      return
    end
    select_charwise(s, start_col, e, #first_line - 1)
  else
    select_charwise(s, start_col, e, math.max(0, #last_line - 1))
  end
end

local function line_content_start_col1(sess, row0, line)
  local block, bs = find_block_at(sess, row0)
  if block and block.kind == "command" and block.prompt_snapshot == nil and bs == row0 and line:sub(1, 2) == "$ " then
    return 3
  end
  return 1
end

local function parse_shell_args(line, min_col1)
  local tokens = {}
  local len = #line
  local i = min_col1

  while i <= len do
    while i <= len and line:sub(i, i):match("%s") do
      i = i + 1
    end
    if i > len then
      break
    end

    local tok_s = i
    local in_squote = false
    local in_dquote = false

    while i <= len do
      local ch = line:sub(i, i)
      if in_squote then
        if ch == "'" then
          in_squote = false
        end
        i = i + 1
      elseif in_dquote then
        if ch == "\\" and i < len then
          i = i + 2
        elseif ch == '"' then
          in_dquote = false
          i = i + 1
        else
          i = i + 1
        end
      else
        if ch == "'" then
          in_squote = true
          i = i + 1
        elseif ch == '"' then
          in_dquote = true
          i = i + 1
        elseif ch == "\\" and i < len then
          i = i + 2
        elseif ch:match("%s") then
          break
        else
          i = i + 1
        end
      end
    end

    table.insert(tokens, { s = tok_s, e = i - 1 })
  end

  return tokens
end

local function select_arg_textobj(sess, around)
  local cursor = vim.api.nvim_win_get_cursor(0)
  local row0 = cursor[1] - 1
  local col1 = cursor[2] + 1
  local line = vim.api.nvim_buf_get_lines(sess.buf, row0, row0 + 1, false)[1] or ""
  local min_col1 = line_content_start_col1(sess, row0, line)
  local tokens = parse_shell_args(line, min_col1)
  if #tokens == 0 then
    return
  end

  local idx = nil
  for i, tok in ipairs(tokens) do
    if col1 >= tok.s and col1 <= tok.e then
      idx = i
      break
    elseif col1 < tok.s then
      idx = i
      break
    end
  end
  if not idx then
    idx = #tokens
  end

  local tok = tokens[idx]
  local s, e = tok.s, tok.e

  if around then
    local next_tok = tokens[idx + 1]
    local prev_tok = tokens[idx - 1]
    if next_tok and next_tok.s > e + 1 then
      e = next_tok.s - 1
    elseif e < #line and line:sub(e + 1, e + 1):match("%s") then
      local j = e + 1
      while j <= #line and line:sub(j, j):match("%s") do
        j = j + 1
      end
      e = j - 1
    elseif prev_tok and prev_tok.e < s - 1 then
      s = prev_tok.e + 1
    elseif s > min_col1 and line:sub(s - 1, s - 1):match("%s") then
      local j = s - 1
      while j >= min_col1 and line:sub(j, j):match("%s") do
        j = j - 1
      end
      s = j + 1
    end
  end

  select_charwise(row0, s - 1, row0, e - 1)
end

local function parse_pipeline_segments(line, min_col1)
  local segs = {}
  local len = #line
  local i = min_col1
  local seg_start = min_col1
  local in_squote = false
  local in_dquote = false

  while i <= len do
    local ch = line:sub(i, i)
    if in_squote then
      if ch == "'" then
        in_squote = false
      end
      i = i + 1
    elseif in_dquote then
      if ch == "\\" and i < len then
        i = i + 2
      elseif ch == '"' then
        in_dquote = false
        i = i + 1
      else
        i = i + 1
      end
    else
      if ch == "'" then
        in_squote = true
        i = i + 1
      elseif ch == '"' then
        in_dquote = true
        i = i + 1
      elseif ch == "\\" and i < len then
        i = i + 2
      elseif ch == "|" then
        if line:sub(i + 1, i + 1) == "|" then
          -- Logical OR (||), not a pipeline separator.
          i = i + 2
        else
          local sep_e = (line:sub(i + 1, i + 1) == "&") and (i + 1) or i
          table.insert(segs, {
            raw_s = seg_start,
            raw_e = i - 1,
            sep_after_s = i,
            sep_after_e = sep_e,
          })
          seg_start = sep_e + 1
          i = seg_start
        end
      else
        i = i + 1
      end
    end
  end

  table.insert(segs, {
    raw_s = seg_start,
    raw_e = len,
  })

  for _, seg in ipairs(segs) do
    local ts = seg.raw_s
    local te = seg.raw_e
    while ts <= te and line:sub(ts, ts):match("%s") do
      ts = ts + 1
    end
    while te >= ts and line:sub(te, te):match("%s") do
      te = te - 1
    end
    seg.trim_s = ts
    seg.trim_e = te
  end

  return segs
end

local function select_pipe_textobj(sess, around)
  local cursor = vim.api.nvim_win_get_cursor(0)
  local row0 = cursor[1] - 1
  local col1 = cursor[2] + 1
  local line = vim.api.nvim_buf_get_lines(sess.buf, row0, row0 + 1, false)[1] or ""
  local min_col1 = line_content_start_col1(sess, row0, line)
  local segs = parse_pipeline_segments(line, min_col1)
  if #segs == 0 then
    return
  end

  local idx = nil
  for i, seg in ipairs(segs) do
    if col1 >= seg.raw_s and col1 <= seg.raw_e then
      idx = i
      break
    elseif seg.sep_after_s and col1 >= seg.sep_after_s and col1 <= seg.sep_after_e then
      idx = i
      break
    elseif col1 < seg.raw_s then
      idx = i
      break
    end
  end
  if not idx then
    idx = #segs
  end

  local seg = segs[idx]
  if seg.trim_s > seg.trim_e then
    return
  end

  local s, e = seg.trim_s, seg.trim_e
  if around and #segs > 1 then
    if idx < #segs then
      local next_seg = segs[idx + 1]
      if next_seg.trim_s <= next_seg.trim_e then
        e = next_seg.trim_s - 1
      else
        e = seg.sep_after_e
      end
    else
      local prev_seg = segs[idx - 1]
      if prev_seg.trim_s <= prev_seg.trim_e then
        s = prev_seg.trim_e + 1
      else
        s = prev_seg.sep_after_s
      end
    end
  end

  select_charwise(row0, s - 1, row0, e - 1)
end

-- ============================================================================
-- Buffer Actions: History Purge, Quickfix, Execution Diff, Pipe Filter
-- ============================================================================

local function clear_session_buffer(sess)
  if sess.lifecycle ~= "idle" then
    return
  end
  local buf = sess.buf
  clear_lsp_diagnostics(sess)
  with_modifiable(sess, function()
    vim.api.nvim_buf_clear_namespace(buf, S.ns_blocks, 0, -1)
    vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, 0, -1)
    vim.api.nvim_buf_clear_namespace(buf, S.ns_meta, 0, -1)
    vim.api.nvim_buf_clear_namespace(buf, S.ns_prompt_prefix, 0, -1)
    vim.api.nvim_buf_clear_namespace(buf, S.ns_history_prompt, 0, -1)
    sess.blocks = {}
    sess.blocks_by_cmd_id = {}
    sess.exec_order = {}
    sess.active_prompt_id = nil
    sess.stashed_prompt_draft = nil
    sess.running_cmd_id = nil
    sess.pending_viewport_clear = false
    sess.lifecycle = "idle"
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "" })
    local prompt = create_prompt_at_bottom(sess)
    refresh_prompt_prefix(sess)
    focus_prompt(sess, prompt, true)
  end, true)
  vim.cmd("redrawstatus")
  safe_rpcnotify("nvsh_clear", buf)
end

local function pipe_filter_command(sess, opts)
  local cmd_text = vim.trim(opts.args or "")
  if cmd_text == "" then
    return
  end
  local line1 = opts.line1 or 1
  local line2 = opts.line2 or line1
  local lines = vim.api.nvim_buf_get_lines(sess.buf, line1 - 1, line2, false)
  local stdin_input = table.concat(lines, "\n") .. "\n"
  if not submit_text_as_new_block(sess, cmd_text, stdin_input, nil) then
    return
  end
end

local function quickfix_from_output(sess, opts)
  local out_block = nil
  local cmd_label = "output"
  local arg_id = opts and opts.args and tonumber(vim.trim(opts.args)) or nil
  if arg_id then
    local pair = sess.blocks_by_cmd_id[arg_id]
    if pair and pair.output_block then
      out_block = pair.output_block
      cmd_label = pair.meta and pair.meta.command or cmd_label
    end
  else
    out_block = find_target_output_block(sess)
    if out_block and out_block.cmd_id then
      local pair = sess.blocks_by_cmd_id[out_block.cmd_id]
      if pair and pair.meta then
        cmd_label = pair.meta.command
      end
    end
  end

  if not out_block then
    vim.notify("NvshQuickfix: no output block found", vim.log.levels.WARN)
    return
  end
  local s, e = get_block_range(sess, out_block)
  if not s then
    return
  end
  local lines = vim.api.nvim_buf_get_lines(sess.buf, s, e + 1, false)
  vim.fn.setqflist({}, "r", {
    title = string.format("nvsh [%s]: %s", sess.cwd, cmd_label),
    lines = lines,
  })
end

local function execution_diff(sess, opts)
  local fargs = (opts and opts.fargs) or {}
  local id_a, id_b
  if #fargs >= 2 then
    id_a = tonumber(fargs[1])
    id_b = tonumber(fargs[2])
  elseif #fargs == 1 then
    id_a = tonumber(fargs[1])
    id_b = sess.exec_order[#sess.exec_order]
  else
    if #sess.exec_order < 2 then
      vim.notify("NvshDiff: need at least two executions", vim.log.levels.WARN)
      return
    end
    id_a = sess.exec_order[#sess.exec_order - 1]
    id_b = sess.exec_order[#sess.exec_order]
  end

  local pair_a = id_a and sess.blocks_by_cmd_id[id_a]
  local pair_b = id_b and sess.blocks_by_cmd_id[id_b]
  if not pair_a or not pair_b or not pair_a.output_block or not pair_b.output_block then
    vim.notify("NvshDiff: execution not found", vim.log.levels.WARN)
    return
  end

  local function read_output(ob)
    local s, e = get_block_range(sess, ob)
    if not s then
      return {}
    end
    if not ob.has_lines then
      return {}
    end
    return vim.api.nvim_buf_get_lines(sess.buf, s, e + 1, false)
  end

  local lines_a = read_output(pair_a.output_block)
  local lines_b = read_output(pair_b.output_block)

  S.diff_seq = S.diff_seq + 1
  local function make_ro_scratch(lines, suffix)
    local b = vim.api.nvim_create_buf(false, true)
    vim.bo[b].buftype = "nofile"
    vim.bo[b].bufhidden = "wipe"
    vim.bo[b].swapfile = false
    vim.bo[b].modifiable = true
    vim.api.nvim_buf_set_lines(b, 0, -1, false, lines)
    vim.bo[b].modifiable = false
    vim.bo[b].readonly = true
    pcall(vim.api.nvim_buf_set_name, b, string.format("nvsh://diff/%d/%s", S.diff_seq, suffix))
    return b
  end

  local buf_a = make_ro_scratch(lines_a, tostring(id_a))
  local buf_b = make_ro_scratch(lines_b, tostring(id_b))

  with_window_policy_suppressed(function()
    vim.cmd("tab split")
    vim.api.nvim_win_set_buf(0, buf_a)
    vim.cmd("diffthis")
    vim.cmd("rightbelow vsplit")
    vim.api.nvim_win_set_buf(0, buf_b)
    vim.cmd("diffthis")
  end)
end


M.jump_command_header = jump_command_header
M.select_output_textobj = select_output_textobj
M.select_command_textobj = select_command_textobj
M.select_arg_textobj = select_arg_textobj
M.select_pipe_textobj = select_pipe_textobj
M.clear_session_buffer = clear_session_buffer
M.pipe_filter_command = pipe_filter_command
M.quickfix_from_output = quickfix_from_output
M.execution_diff = execution_diff

return M
