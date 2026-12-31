local S = require("nvsh.state")
local blocks = require("nvsh.blocks")
local lsp = require("nvsh.lsp")

local emit_user_event = S.emit_user_event
local safe_rpcnotify = S.safe_rpcnotify
local safe_rpcrequest = S.safe_rpcrequest

local apply_history_prompt_extmarks = blocks.apply_history_prompt_extmarks
local create_prompt_at_bottom = blocks.create_prompt_at_bottom
local effective_shiftwidth = blocks.effective_shiftwidth
local extract_block_command = blocks.extract_block_command
local find_block_at = blocks.find_block_at
local find_block_by_id = blocks.find_block_by_id
local focus_prompt = blocks.focus_prompt
local get_block_range = blocks.get_block_range
local highlight_command_block = blocks.highlight_command_block
local invoke_decorator = blocks.invoke_decorator
local load_text_into_active_prompt = blocks.load_text_into_active_prompt
local refresh_prompt_prefix = blocks.refresh_prompt_prefix
local remove_block_at = blocks.remove_block_at
local set_block_marks = blocks.set_block_marks
local snapshot_current_prompt = blocks.snapshot_current_prompt
local sync_active_prompt_end = blocks.sync_active_prompt_end
local with_modifiable = blocks.with_modifiable

local clear_lsp_diagnostics = lsp.clear_lsp_diagnostics
local request_lsp_on_type_format = lsp.request_lsp_on_type_format
local request_prompt_diagnostics = lsp.request_prompt_diagnostics

local M = {}

-- ============================================================================
-- Command Submission & Prompt Editing
-- ============================================================================

local function submit_text_as_new_block(sess, command_text, stdin_input, reuse_prompt_block)
  if sess.lifecycle ~= "idle" or sess.exited then
    return false
  end
  local buf = sess.buf
  sess.next_cmd_id = sess.next_cmd_id + 1
  local cmd_id = sess.next_cmd_id
  local prompt_snap = snapshot_current_prompt(sess)

  local cmd_block
  local out_start_row

  with_modifiable(sess, function()
    local cmd_start_row, cmd_end_row
    if reuse_prompt_block then
      cmd_block = reuse_prompt_block
      local cached = sess.lsp and sess.lsp.last_semantic_tokens
      if
        cached
        and cached.ap_id == reuse_prompt_block.id
        and cached.tick == vim.api.nvim_buf_get_changedtick(buf)
        and type(cached.tokens) == "table"
        and #cached.tokens > 0
      then
        cmd_block.semantic_tokens = vim.deepcopy(cached.tokens)
      end
      cmd_block.kind = "command"
      cmd_block.cmd_id = cmd_id
      cmd_block.prompt_snapshot = prompt_snap
      sess.active_prompt_id = nil
      sess.stashed_prompt_draft = nil
      cmd_start_row, cmd_end_row = get_block_range(sess, cmd_block)
      out_start_row = cmd_end_row + 1
    else
      -- Unconditionally remove active prompt before appending a fresh execution so
      -- historical blocks never land below the active prompt. Stash any non-empty
      -- draft to restore into the new bottom prompt once the command finishes.
      if sess.active_prompt_id then
        local ap, ap_idx = find_block_by_id(sess, sess.active_prompt_id)
        if ap then
          local draft = extract_block_command(sess, ap)
          if not draft:match("^%s*$") then
            sess.stashed_prompt_draft = draft
          end
          remove_block_at(sess, ap_idx)
        end
        sess.active_prompt_id = nil
      end

      local raw_lines = vim.split(command_text, "\n", { plain = true })
      if #raw_lines == 0 then
        raw_lines = { "" }
      end
      if prompt_snap == nil then
        raw_lines[1] = "$ " .. raw_lines[1]
      end

      local insert_row = vim.api.nvim_buf_line_count(buf)
      local replace_first = (#sess.blocks == 0 and insert_row == 1 and (vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1] or "") == "")
      if replace_first then
        insert_row = 0
      end

      sess.next_block_id = sess.next_block_id + 1
      cmd_start_row = insert_row
      cmd_end_row = insert_row + #raw_lines - 1
      cmd_block = {
        id = sess.next_block_id,
        kind = "command",
        cmd_id = cmd_id,
        prompt_snapshot = prompt_snap,
        pending_range = { cmd_start_row, cmd_end_row },
      }
      table.insert(sess.blocks, cmd_block)

      out_start_row = cmd_end_row + 1
      -- Register output block & metadata before mutating lines so foldexpr evaluates accurately.
      sess.next_block_id = sess.next_block_id + 1
      local out_block = {
        id = sess.next_block_id,
        kind = "output",
        cmd_id = cmd_id,
        has_lines = false,
        pending_range = { out_start_row, out_start_row },
      }
      table.insert(sess.blocks, out_block)
      sess.blocks_by_cmd_id[cmd_id] = {
        cmd_block = cmd_block,
        output_block = out_block,
        meta = {
          cmd_id = cmd_id,
          command = command_text,
          stdin_input = stdin_input,
          status = "running",
          exit_code = nil,
          duration_ms = nil,
          cwd = sess.cwd,
        },
      }

      local combined = {}
      for i, l in ipairs(raw_lines) do
        combined[i] = l
      end
      combined[#combined + 1] = ""
      if replace_first then
        vim.api.nvim_buf_set_lines(buf, 0, 1, false, combined)
      else
        vim.api.nvim_buf_set_lines(buf, insert_row, insert_row, false, combined)
      end

      cmd_block.pending_range = nil
      out_block.pending_range = nil
      set_block_marks(sess, cmd_block, cmd_start_row, cmd_end_row)
      set_block_marks(sess, out_block, out_start_row, out_start_row)
      highlight_command_block(sess, cmd_block)

      table.insert(sess.exec_order, cmd_id)
      sess.running_cmd_id = cmd_id
      sess.lifecycle = "running"

      if vim.api.nvim_get_current_buf() == buf then
        vim.api.nvim_win_set_cursor(0, { out_start_row + 1, 0 })
      end
      return
    end

    sess.next_block_id = sess.next_block_id + 1
    local out_block = {
      id = sess.next_block_id,
      kind = "output",
      cmd_id = cmd_id,
      has_lines = false,
      pending_range = { out_start_row, out_start_row },
    }

    local inserted = false
    for idx, b in ipairs(sess.blocks) do
      if b.id == cmd_block.id then
        table.insert(sess.blocks, idx + 1, out_block)
        inserted = true
        break
      end
    end
    if not inserted then
      table.insert(sess.blocks, out_block)
    end

    local meta = {
      cmd_id = cmd_id,
      command = command_text,
      stdin_input = stdin_input,
      status = "running",
      exit_code = nil,
      duration_ms = nil,
      cwd = sess.cwd,
    }

    sess.blocks_by_cmd_id[cmd_id] = {
      cmd_block = cmd_block,
      output_block = out_block,
      meta = meta,
    }

    -- Re-set the frozen command header ("$ " .. line 1) + new output line together so Neovim
    -- evaluates foldexpr on BOTH the command header (">1") and the output line ("1") immediately.
    local cmd_lines = vim.api.nvim_buf_get_lines(buf, cmd_start_row, cmd_end_row + 1, false)
    if #cmd_lines == 0 then
      cmd_lines = { "" }
    end
    if prompt_snap == nil then
      cmd_lines[1] = "$ " .. cmd_lines[1]
    end
    cmd_lines[#cmd_lines + 1] = ""
    cmd_block.pending_range = { cmd_start_row, cmd_end_row }
    vim.api.nvim_buf_set_lines(buf, cmd_start_row, cmd_end_row + 1, false, cmd_lines)
    cmd_block.pending_range = nil
    out_block.pending_range = nil
    set_block_marks(sess, cmd_block, cmd_start_row, cmd_end_row)
    set_block_marks(sess, out_block, out_start_row, out_start_row)
    highlight_command_block(sess, cmd_block)

    table.insert(sess.exec_order, cmd_id)
    sess.running_cmd_id = cmd_id
    sess.lifecycle = "running"

    if vim.api.nvim_get_current_buf() == buf then
      vim.api.nvim_win_set_cursor(0, { out_start_row + 1, 0 })
    end
  end, false)

  clear_lsp_diagnostics(sess)
  if sess.lsp and sess.lsp.client_id then
    pcall(vim.lsp.semantic_tokens.force_refresh, buf)
  end

  if vim.api.nvim_get_current_buf() == buf then
    vim.cmd("stopinsert")
  end
  vim.cmd("redrawstatus")
  invoke_decorator(sess, cmd_id)
  emit_user_event("NvshCommandSubmitted", {
    buf = buf,
    cmd_id = cmd_id,
    command = command_text,
  })
  safe_rpcnotify(
    "nvsh_submit",
    buf,
    cmd_id,
    command_text,
    stdin_input ~= nil and stdin_input or vim.NIL
  )
  return true
end


local function insert_newline_in_prompt(sess)
  local buf = sess.buf
  if not sess.active_prompt_id then
    return
  end
  local prompt = find_block_by_id(sess, sess.active_prompt_id)
  if not prompt then
    return
  end
  local ps, pe = get_block_range(sess, prompt)
  if not ps then
    return
  end
  local cursor = vim.api.nvim_win_get_cursor(0)
  local row0 = cursor[1] - 1
  local col = cursor[2]
  if row0 < ps or row0 > pe then
    return
  end

  local line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""
  local before = line:sub(1, col)
  local after = line:sub(col + 1)

  with_modifiable(sess, function()
    vim.api.nvim_buf_set_lines(buf, row0, row0 + 1, false, { before, after })
    set_block_marks(sess, prompt, ps, pe + 1)
    refresh_prompt_prefix(sess)
    vim.api.nvim_win_set_cursor(0, { row0 + 2, 0 })
  end, false)
  request_lsp_on_type_format(sess, row0 + 1, 0, "\n", true)
  request_prompt_diagnostics(sess, false)
end

local function handle_enter_in_prompt(sess, enter_insert)
  sync_active_prompt_end(sess)
  local buf = sess.buf
  local prompt = find_block_by_id(sess, sess.active_prompt_id)
  if not prompt then
    return
  end
  local text = extract_block_command(sess, prompt)
  if text:match("^%s*$") then
    local ps, pe = get_block_range(sess, prompt)
    if ps and pe then
      clear_lsp_diagnostics(sess)
      local prompt_snap = snapshot_current_prompt(sess)
      local new_prompt = nil
      with_modifiable(sess, function()
        prompt.kind = "blank"
        prompt.prompt_snapshot = prompt_snap
        sess.active_prompt_id = nil
        vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, ps, ps + 1)
        if prompt_snap ~= nil then
          vim.api.nvim_buf_set_lines(buf, ps, pe + 1, false, { "" })
          set_block_marks(sess, prompt, ps, ps)
          apply_history_prompt_extmarks(sess, prompt, ps, ps)
        else
          vim.api.nvim_buf_set_lines(buf, ps, pe + 1, false, { "$ " })
          set_block_marks(sess, prompt, ps, ps)
          vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, ps, 0, {
            end_row = ps,
            end_col = 2,
            hl_group = "NvshPromptPrefix",
          })
        end
        new_prompt = create_prompt_at_bottom(sess)
      end, true)
      if new_prompt then
        focus_prompt(sess, new_prompt, enter_insert ~= false)
      end
    end
    return
  end

  local ok, complete = safe_rpcrequest("nvsh_is_complete", buf, text)
  if ok and complete == false then
    insert_newline_in_prompt(sess)
    return
  end

  submit_text_as_new_block(sess, text, nil, prompt)
end

local function handle_normal_enter(sess)
  sync_active_prompt_end(sess)
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local block = find_block_at(sess, row)
  if not block then
    return
  end
  if block.kind == "prompt" and block.id == sess.active_prompt_id then
    handle_enter_in_prompt(sess, false)
  elseif block.kind == "command" then
    local text = extract_block_command(sess, block)
    if not text:match("^%s*$") then
      local pair = block.cmd_id and sess.blocks_by_cmd_id[block.cmd_id]
      local stdin_input = pair and pair.meta and pair.meta.stdin_input or nil
      if not submit_text_as_new_block(sess, text, stdin_input, nil) then
        return
      end
    end
  end
end

local function step_history(sess, delta)
  local buf = sess.buf
  if not sess.active_prompt_id then
    return
  end
  local prompt = find_block_by_id(sess, sess.active_prompt_id)
  if not prompt then
    return
  end
  local current = extract_block_command(sess, prompt)
  local ok, entry = safe_rpcrequest("nvsh_history", buf, delta, current)
  if not ok or type(entry) ~= "string" then
    return
  end
  load_text_into_active_prompt(sess, entry, false)
end


M.submit_text_as_new_block = submit_text_as_new_block
M.effective_shiftwidth = effective_shiftwidth
M.insert_newline_in_prompt = insert_newline_in_prompt
M.handle_enter_in_prompt = handle_enter_in_prompt
M.handle_normal_enter = handle_normal_enter
M.step_history = step_history

return M
