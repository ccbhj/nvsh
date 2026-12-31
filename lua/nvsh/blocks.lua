local S = require("nvsh.state")
local ansi = require("nvsh.ansi")

local M = {}

local function build_virt_chunks(item, default_hl)
  local text = type(item) == "table" and (item[1] or "") or ""
  local spans = type(item) == "table" and item[2] or nil
  if text == "" then
    return {}
  end
  if type(spans) ~= "table" or #spans == 0 then
    return { { text, default_hl } }
  end
  local chunks = {}
  local pos = 0
  local total = #text
  for _, sp in ipairs(spans) do
    local sc = math.max(0, math.min(sp[1] or 0, total))
    local ec = math.max(sc, math.min(sp[2] or sc, total))
    if sc > pos then
      table.insert(chunks, { text:sub(pos + 1, sc), default_hl })
    end
    if ec > sc then
      local hl = ansi.ensure_ansi_hl(sp[3], sp[4], sp[5], sp[6], sp[7], sp[8], sp[9])
      table.insert(chunks, { text:sub(sc + 1, ec), hl })
      pos = ec
    end
  end
  if pos < total then
    table.insert(chunks, { text:sub(pos + 1), default_hl })
  end
  return chunks
end

local function get_block_range(sess, block)
  if block.pending_range then
    return block.pending_range[1], block.pending_range[2]
  end
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return nil, nil
  end
  local s = vim.api.nvim_buf_get_extmark_by_id(buf, S.ns_blocks, block.start_mark, {})
  local e = vim.api.nvim_buf_get_extmark_by_id(buf, S.ns_blocks, block.end_mark, {})
  if #s == 0 or #e == 0 then
    return nil, nil
  end
  local start_row = s[1]
  local end_row = math.max(start_row, e[1])
  return start_row, end_row
end

local function set_block_marks(sess, block, start_row, end_row)
  local buf = sess.buf
  local last_line = vim.api.nvim_buf_get_lines(buf, end_row, end_row + 1, false)[1] or ""
  block.start_mark = vim.api.nvim_buf_set_extmark(buf, S.ns_blocks, start_row, 0, {
    id = block.start_mark,
    right_gravity = true,
  })
  block.end_mark = vim.api.nvim_buf_set_extmark(buf, S.ns_blocks, end_row, #last_line, {
    id = block.end_mark,
    right_gravity = true,
  })
end

local function find_block_at(sess, row)
  for _, block in ipairs(sess.blocks) do
    local s, e = get_block_range(sess, block)
    if s and row >= s and row <= e then
      return block, s, e
    end
  end
  return nil, nil, nil
end

local function find_block_by_id(sess, id)
  if not id then
    return nil, nil
  end
  for idx, b in ipairs(sess.blocks) do
    if b.id == id then
      return b, idx
    end
  end
  return nil, nil
end

local function build_prompt_extmark_opts(prefix, pre_lines)
  local chunks = build_virt_chunks(prefix, "NvshPromptPrefix")
  local opts = {
    virt_text = chunks,
    virt_text_pos = "inline",
    right_gravity = false,
  }
  if type(pre_lines) == "table" and #pre_lines > 0 then
    local vlines = {}
    for _, line_item in ipairs(pre_lines) do
      table.insert(vlines, build_virt_chunks(line_item, "NvshPromptPrefix"))
    end
    opts.virt_lines = vlines
    opts.virt_lines_above = true
  end
  return opts
end

local function snapshot_current_prompt(sess)
  if sess.prompt_prefix == nil then
    return nil
  end
  return {
    prefix = vim.deepcopy(sess.prompt_prefix),
    pre_lines = vim.deepcopy(sess.prompt_pre_lines or {}),
    continuation = sess.prompt_continuation and vim.deepcopy(sess.prompt_continuation) or nil,
  }
end

local function apply_history_prompt_extmarks(sess, block, s, e)
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) or not s or not e then
    return
  end
  vim.api.nvim_buf_clear_namespace(buf, S.ns_history_prompt, s, e + 1)
  local snap = block and block.prompt_snapshot
  if not snap then
    return
  end
  vim.api.nvim_buf_set_extmark(
    buf,
    S.ns_history_prompt,
    s,
    0,
    build_prompt_extmark_opts(snap.prefix, snap.pre_lines)
  )
  for r = s + 1, e do
    if snap.continuation ~= nil then
      vim.api.nvim_buf_set_extmark(buf, S.ns_history_prompt, r, 0, {
        virt_text = build_virt_chunks(snap.continuation, "NvshPromptPrefix"),
        virt_text_pos = "inline",
        right_gravity = false,
      })
    else
      vim.api.nvim_buf_set_extmark(buf, S.ns_history_prompt, r, 0, {
        virt_text = { { "> ", "NvshPromptPrefix" } },
        virt_text_pos = "inline",
        right_gravity = false,
      })
    end
  end
end

local function refresh_prompt_prefix(sess)
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if sess.lifecycle ~= "idle" or not sess.active_prompt_id then
    vim.api.nvim_buf_clear_namespace(buf, S.ns_prompt_prefix, 0, -1)
    return
  end
  local ap = find_block_by_id(sess, sess.active_prompt_id)
  if not ap then
    vim.api.nvim_buf_clear_namespace(buf, S.ns_prompt_prefix, 0, -1)
    return
  end
  local ps, pe = get_block_range(sess, ap)
  local lc = vim.api.nvim_buf_line_count(buf)
  if not ps or not pe or ps < 0 or ps >= lc then
    vim.api.nvim_buf_clear_namespace(buf, S.ns_prompt_prefix, 0, -1)
    return
  end
  pe = math.min(pe, lc - 1)
  local expected_count = pe - ps + 1
  local prompt_ver = sess.prompt_version or 0
  local existing = vim.api.nvim_buf_get_extmarks(buf, S.ns_prompt_prefix, 0, -1, {})
  if #existing == expected_count and sess.rendered_prompt_version == prompt_ver then
    local ok = true
    for i = 1, expected_count do
      if existing[i][2] ~= ps + i - 1 or existing[i][3] ~= 0 then
        ok = false
        break
      end
    end
    if ok then
      return
    end
  end
  vim.api.nvim_buf_clear_namespace(buf, S.ns_prompt_prefix, 0, -1)
  sess.rendered_prompt_version = prompt_ver
  for r = ps, pe do
    if r == ps and sess.prompt_prefix ~= nil then
      vim.api.nvim_buf_set_extmark(
        buf,
        S.ns_prompt_prefix,
        r,
        0,
        build_prompt_extmark_opts(sess.prompt_prefix, sess.prompt_pre_lines)
      )
    elseif r > ps and sess.prompt_continuation ~= nil then
      local chunks = build_virt_chunks(sess.prompt_continuation, "NvshPromptPrefix")
      vim.api.nvim_buf_set_extmark(buf, S.ns_prompt_prefix, r, 0, {
        virt_text = chunks,
        virt_text_pos = "inline",
        right_gravity = false,
      })
    else
      local prefix = (r == ps) and "$ " or "> "
      vim.api.nvim_buf_set_extmark(buf, S.ns_prompt_prefix, r, 0, {
        virt_text = { { prefix, "NvshPromptPrefix" } },
        virt_text_pos = "inline",
        right_gravity = false,
      })
    end
  end
end

local with_modifiable
local highlight_command_block

local function snapshot_immutable_history(sess)
  local buf = sess.buf
  if not sess.active_prompt_id or not vim.api.nvim_buf_is_valid(buf) then
    sess.immutable_snapshot = nil
    sess.history_tampered = nil
    return
  end
  local ap = find_block_by_id(sess, sess.active_prompt_id)
  if not ap then
    sess.immutable_snapshot = nil
    sess.history_tampered = nil
    return
  end
  local ps = get_block_range(sess, ap)
  if not ps or ps <= 0 then
    sess.immutable_snapshot = { count = 0, lines = {}, block_ranges = {} }
    sess.history_tampered = nil
    return
  end
  local lines = vim.api.nvim_buf_get_lines(buf, 0, ps, false)
  local block_ranges = {}
  for _, b in ipairs(sess.blocks) do
    if b.id == ap.id then
      break
    end
    local bs, be = get_block_range(sess, b)
    if bs and be and bs < ps then
      table.insert(block_ranges, { block = b, s = bs, e = math.min(be, ps - 1) })
    end
  end
  sess.immutable_snapshot = {
    count = ps,
    lines = lines,
    block_ranges = block_ranges,
  }
  sess.history_tampered = nil
end

local function restore_immutable_history_if_tampered(sess)
  local buf = sess.buf
  if sess.internal_edit or not sess.history_tampered or not vim.api.nvim_buf_is_valid(buf) then
    return false
  end
  local snap = sess.immutable_snapshot
  local tampered = sess.history_tampered
  sess.history_tampered = nil
  if not snap or snap.count <= 0 then
    return false
  end

  with_modifiable(sess, function()
    local lc = vim.api.nvim_buf_line_count(buf)
    local cur_prefix_end = math.max(0, math.min(lc, tampered.prefix_end or snap.count))
    vim.api.nvim_buf_set_lines(buf, 0, cur_prefix_end, false, snap.lines)

    for _, br in ipairs(snap.block_ranges) do
      set_block_marks(sess, br.block, br.s, br.e)
      if br.block.kind == "command" then
        highlight_command_block(sess, br.block)
      elseif br.block.kind == "blank" then
        apply_history_prompt_extmarks(sess, br.block, br.s, br.e)
      end
    end

    local new_lc = vim.api.nvim_buf_line_count(buf)
    if new_lc <= snap.count then
      vim.api.nvim_buf_set_lines(buf, snap.count, snap.count, false, { "" })
      new_lc = snap.count + 1
    end
    local ap = find_block_by_id(sess, sess.active_prompt_id)
    if ap then
      set_block_marks(sess, ap, snap.count, new_lc - 1)
    end
    if vim.api.nvim_get_current_buf() == buf then
      local cur = vim.api.nvim_win_get_cursor(0)
      if cur[1] - 1 < snap.count then
        vim.api.nvim_win_set_cursor(0, { snap.count + 1, 0 })
      end
    end
  end, false)
  return true
end

local function sync_active_prompt_end(sess)
  local buf = sess.buf
  if
    sess.internal_edit
    or sess.syncing_prompt
    or sess.history_tampered
    or not sess.active_prompt_id
    or not vim.api.nvim_buf_is_valid(buf)
  then
    return
  end
  sess.syncing_prompt = true
  local ok, err = pcall(function()
    local ap, idx = find_block_by_id(sess, sess.active_prompt_id)
    if not ap or idx ~= #sess.blocks then
      return
    end
    local last_row = vim.api.nvim_buf_line_count(buf) - 1
    if last_row < 0 then
      return
    end
    local expected_start = 0
    if idx > 1 then
      local _, prev_e = get_block_range(sess, sess.blocks[idx - 1])
      if prev_e then
        expected_start = prev_e + 1
      end
    end
    if last_row < expected_start then
      local mod_ok, mod_err = pcall(with_modifiable, sess, function()
        vim.api.nvim_buf_set_lines(buf, expected_start, expected_start, false, { "" })
        set_block_marks(sess, ap, expected_start, expected_start)
        refresh_prompt_prefix(sess)
        if vim.api.nvim_get_current_buf() == buf then
          vim.api.nvim_win_set_cursor(0, { expected_start + 1, 0 })
        end
      end, false)
      if not mod_ok then
        if tostring(mod_err):find("E565", 1, true) then
          vim.schedule(function()
            if not sess.destroyed and vim.api.nvim_buf_is_valid(buf) then
              sync_active_prompt_end(sess)
            end
          end)
        else
          error(mod_err)
        end
      end
      return
    end
    local ps, pe = get_block_range(sess, ap)
    if not ps or ps > last_row or ps ~= expected_start or pe ~= last_row then
      set_block_marks(sess, ap, math.min(expected_start, last_row), last_row)
    end
    refresh_prompt_prefix(sess)
  end)
  sess.syncing_prompt = false
  if not ok then
    error(err)
  end
end

-- ADR-0002: Both Command Headers and Output Blocks are strictly read-only.
-- Only rows >= active_prompt.start_row are mutable.
local function in_readonly_zone(sess, row)
  if sess.lifecycle == "running" or not sess.active_prompt_id then
    return true
  end
  local ap, idx = find_block_by_id(sess, sess.active_prompt_id)
  if not ap or idx ~= #sess.blocks then
    return true
  end
  local ps = get_block_range(sess, ap)
  if ps and row >= ps then
    return false
  end
  return true
end

local function update_modifiable(sess)
  local buf = sess.buf
  if sess.internal_edit or not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if sess.history_tampered then
    restore_immutable_history_if_tampered(sess)
    return
  end
  if vim.api.nvim_get_current_buf() ~= buf then
    return
  end
  sync_active_prompt_end(sess)
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local ro = in_readonly_zone(sess, row)
  local mode_prefix = vim.fn.mode():sub(1, 1)
  if not ro and (mode_prefix == "v" or mode_prefix == "V" or mode_prefix == "\22") then
    local vrow = vim.fn.line("v") - 1
    if in_readonly_zone(sess, vrow) then
      ro = true
    end
  end
  vim.bo[buf].modifiable = not ro
  if ro and mode_prefix == "i" then
    vim.cmd("stopinsert")
  end
end

-- ADR-0002: Internal structural edits use undolevels = -1 so they never enter
-- the undo tree; reset_undo clears the buffer's undo tree for a fresh Active Prompt.
with_modifiable = function(sess, fn, reset_undo)
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  local saved_ul = vim.bo[buf].undolevels
  if saved_ul == -1 then
    saved_ul = vim.go.undolevels
    if saved_ul == -1 then
      saved_ul = 1000
    end
  end
  sess.internal_edit = true
  vim.bo[buf].modifiable = true
  if reset_undo then
    vim.bo[buf].undolevels = -1
  else
    pcall(vim.cmd, "silent! undojoin")
  end
  local ok, err = pcall(fn)
  if ok and reset_undo then
    -- Ensure at least one buffer line rewrite occurred while undolevels = -1
    -- so Neovim clears undotree().entries cleanly.
    local lc = vim.api.nvim_buf_line_count(buf)
    if lc > 0 then
      local ap = find_block_by_id(sess, sess.active_prompt_id)
      local ps, pe = nil, nil
      if ap then
        ps, pe = get_block_range(sess, ap)
      end
      local target_row = pe or (lc - 1)
      local line = vim.api.nvim_buf_get_lines(buf, target_row, target_row + 1, false)[1] or ""
      vim.api.nvim_buf_set_lines(buf, target_row, target_row + 1, false, { line })
      if ap and ps and pe then
        set_block_marks(sess, ap, ps, pe)
      end
    end
  end
  if ok then
    refresh_prompt_prefix(sess)
    snapshot_immutable_history(sess)
  end
  if reset_undo then
    vim.bo[buf].undolevels = saved_ul
  end
  sess.internal_edit = false
  update_modifiable(sess)
  if not ok then
    error(err)
  end
end

local SEMANTIC_TOKEN_TYPES = {
  "keyword",
  "function",
  "operator",
  "variable",
  "string",
  "comment",
  "parameter",
  "number",
}

local function semantic_token_hl_group(tok_type, tok_mods)
  if tok_type == 1 and math.floor((tok_mods or 0) / 2) % 2 == 1 then
    return "@lsp.typemod.function.unknown.nvsh"
  end
  local name = SEMANTIC_TOKEN_TYPES[(tok_type or -1) + 1]
  if name then
    return "@lsp.type." .. name
  end
  return nil
end

highlight_command_block = function(sess, block)
  local buf = sess.buf
  local s, e = get_block_range(sess, block)
  if not s then
    return
  end
  vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, s, e + 1)
  local has_snap = block.prompt_snapshot ~= nil
  local has_tokens = type(block.semantic_tokens) == "table" and #block.semantic_tokens > 0
  if has_tokens then
    local first_line_offset = 0
    if not has_snap then
      local first_line = vim.api.nvim_buf_get_lines(buf, s, s + 1, false)[1] or ""
      if first_line:sub(1, 2) == "$ " then
        vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, s, 0, {
          end_row = s,
          end_col = 2,
          hl_group = "NvshPromptPrefix",
        })
        first_line_offset = 2
      end
    end
    for _, tok in ipairs(block.semantic_tokens) do
      if type(tok) == "table" then
        local rel_line = tonumber(tok[1]) or 0
        local r = s + rel_line
        if r >= s and r <= e then
          local line = vim.api.nvim_buf_get_lines(buf, r, r + 1, false)[1] or ""
          local offset = (rel_line == 0) and first_line_offset or 0
          local sc = math.max(0, math.min(offset + (tonumber(tok[2]) or 0), #line))
          local ec = math.max(sc, math.min(sc + (tonumber(tok[3]) or 0), #line))
          local hl = semantic_token_hl_group(tonumber(tok[4]), tonumber(tok[5]))
          if hl and ec > sc then
            vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, r, sc, {
              end_row = r,
              end_col = ec,
              hl_group = hl,
            })
          end
        end
      end
    end
  else
    for r = s, e do
      local line = vim.api.nvim_buf_get_lines(buf, r, r + 1, false)[1] or ""
      if not has_snap and r == s and line:sub(1, 2) == "$ " then
        vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, r, 0, {
          end_row = r,
          end_col = 2,
          hl_group = "NvshPromptPrefix",
        })
        if #line > 2 then
          vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, r, 2, {
            end_row = r,
            end_col = #line,
            hl_group = "NvshCommandText",
          })
        end
      elseif #line > 0 then
        vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, r, 0, {
          end_row = r,
          end_col = #line,
          hl_group = "NvshCommandText",
        })
      end
    end
  end
  if has_snap then
    apply_history_prompt_extmarks(sess, block, s, e)
  end
end

local function extract_block_command(sess, block)
  local s, e = get_block_range(sess, block)
  if not s then
    return ""
  end
  local lines = vim.api.nvim_buf_get_lines(sess.buf, s, e + 1, false)
  if #lines > 0 and block.kind == "command" and block.prompt_snapshot == nil then
    lines[1] = lines[1]:gsub("^%$ ", "", 1)
  end
  return table.concat(lines, "\n")
end

local function build_exec_meta(sess, cmd_id)
  local pair = sess.blocks_by_cmd_id[cmd_id]
  if not pair or not pair.meta then
    return nil
  end
  local cs, ce = nil, nil
  if pair.cmd_block then
    cs, ce = get_block_range(sess, pair.cmd_block)
  end
  local os, oe = nil, nil
  local out_count = 0
  if pair.output_block then
    os, oe = get_block_range(sess, pair.output_block)
    if os and oe and pair.output_block.has_lines then
      out_count = oe - os + 1
    end
  end
  return {
    cmd_id = pair.meta.cmd_id,
    command = pair.meta.command,
    stdin_input = pair.meta.stdin_input,
    status = pair.meta.status,
    exit_code = pair.meta.exit_code,
    duration_ms = pair.meta.duration_ms,
    cwd = pair.meta.cwd,
    start_row = cs or os,
    end_row = oe or ce,
    cmd_start_row = cs,
    cmd_end_row = ce,
    output_start_row = os,
    output_end_row = oe,
    output_line_count = out_count,
  }
end

local function invoke_decorator(sess, cmd_id)
  if type(S.user_config.decorate_execution) ~= "function" then
    return
  end
  local meta = build_exec_meta(sess, cmd_id)
  if meta then
    pcall(S.user_config.decorate_execution, sess.buf, meta)
  end
end

local function create_prompt_at_bottom(sess, initial_text)
  local buf = sess.buf
  local lines = (type(initial_text) == "string" and initial_text ~= "")
      and vim.split(initial_text, "\n", { plain = true })
    or { "" }
  if #lines == 0 then
    lines = { "" }
  end
  local line_count = vim.api.nvim_buf_line_count(buf)
  local insert_row = line_count
  if #sess.blocks == 0 and line_count == 1 then
    local first = vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1] or ""
    if first == "" then
      insert_row = 0
      vim.api.nvim_buf_set_lines(buf, 0, 1, false, lines)
    else
      vim.api.nvim_buf_set_lines(buf, insert_row, insert_row, false, lines)
    end
  else
    vim.api.nvim_buf_set_lines(buf, insert_row, insert_row, false, lines)
  end

  local end_row = insert_row + #lines - 1
  sess.next_block_id = sess.next_block_id + 1
  local block = {
    id = sess.next_block_id,
    kind = "prompt",
    cmd_id = nil,
  }
  set_block_marks(sess, block, insert_row, end_row)
  table.insert(sess.blocks, block)
  sess.active_prompt_id = block.id
  refresh_prompt_prefix(sess)
  return block, insert_row
end

local function focus_prompt(sess, block, enter_insert)
  local buf = sess.buf
  local _, e = get_block_range(sess, block)
  if not e then
    return
  end
  local max_row = math.max(0, vim.api.nvim_buf_line_count(buf) - 1)
  e = math.min(e, max_row)
  local line = vim.api.nvim_buf_get_lines(buf, e, e + 1, false)[1] or ""
  if vim.api.nvim_get_current_buf() == buf then
    vim.api.nvim_win_set_cursor(0, { e + 1, #line })
    update_modifiable(sess)
    if enter_insert then
      vim.cmd("startinsert!")
    end
  else
    -- Update cursor in any background window showing this session buffer without stealing focus.
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
        pcall(vim.api.nvim_win_set_cursor, win, { e + 1, #line })
      end
    end
  end
end

local function remove_block_at(sess, idx)
  local buf = sess.buf
  local block = sess.blocks[idx]
  if not block then
    return
  end
  local s, e = get_block_range(sess, block)
  if s and e then
    vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, s, e + 1)
    vim.api.nvim_buf_clear_namespace(buf, S.ns_history_prompt, s, e + 1)
    if vim.api.nvim_buf_line_count(buf) > (e - s + 1) then
      vim.api.nvim_buf_set_lines(buf, s, e + 1, false, {})
    else
      vim.api.nvim_buf_set_lines(buf, s, e + 1, false, { "" })
    end
  end
  pcall(vim.api.nvim_buf_del_extmark, buf, S.ns_blocks, block.start_mark)
  pcall(vim.api.nvim_buf_del_extmark, buf, S.ns_blocks, block.end_mark)
  table.remove(sess.blocks, idx)
end

local function load_text_into_active_prompt(sess, text, enter_insert)
  local buf = sess.buf
  local new_lines = vim.split(text or "", "\n", { plain = true })
  if #new_lines == 0 then
    new_lines = { "" }
  end

  with_modifiable(sess, function()
    local prompt = find_block_by_id(sess, sess.active_prompt_id)
    if not prompt then
      prompt = create_prompt_at_bottom(sess)
    end
    local ps, pe = get_block_range(sess, prompt)
    if not ps then
      return
    end
    vim.api.nvim_buf_clear_namespace(buf, S.ns_ansi, ps, pe + 1)
    vim.api.nvim_buf_set_lines(buf, ps, pe + 1, false, new_lines)
    local new_end = ps + #new_lines - 1
    set_block_marks(sess, prompt, ps, new_end)
    refresh_prompt_prefix(sess)
    local last = new_lines[#new_lines]
    if vim.api.nvim_get_current_buf() == buf then
      vim.api.nvim_win_set_cursor(0, { new_end + 1, #last })
    end
  end, false)

  if enter_insert and vim.api.nvim_get_current_buf() == buf then
    if vim.fn.mode():sub(1, 1) ~= "i" then
      vim.api.nvim_feedkeys("A", "ni", false)
    end
  end
  require("nvsh.lsp").request_prompt_diagnostics(sess, false)
end

local function insert_text_into_active_prompt(sess, text, row1, col0, enter_insert)
  if type(text) ~= "string" or text == "" then
    return false
  end
  local buf = sess.buf
  local inserted = false
  local at_eol = true

  with_modifiable(sess, function()
    local prompt = find_block_by_id(sess, sess.active_prompt_id)
    if not prompt then
      prompt = create_prompt_at_bottom(sess)
    end
    local ps, pe = get_block_range(sess, prompt)
    if not ps then
      return
    end

    local target_row
    if type(row1) == "number" then
      target_row = row1 - 1
    elseif vim.api.nvim_get_current_buf() == buf then
      target_row = vim.api.nvim_win_get_cursor(0)[1] - 1
    else
      target_row = pe
    end

    local target_col
    if target_row < ps or target_row > pe then
      target_row = pe
      local end_line = vim.api.nvim_buf_get_lines(buf, pe, pe + 1, false)[1] or ""
      target_col = #end_line
    else
      local cur_line = vim.api.nvim_buf_get_lines(buf, target_row, target_row + 1, false)[1] or ""
      target_col = math.max(0, math.min(type(col0) == "number" and col0 or #cur_line, #cur_line))
    end

    local insert_lines = vim.split(text, "\n", { plain = true })
    vim.api.nvim_buf_set_text(buf, target_row, target_col, target_row, target_col, insert_lines)
    local new_end = pe + (#insert_lines - 1)
    set_block_marks(sess, prompt, ps, new_end)
    refresh_prompt_prefix(sess)

    local new_row0
    local new_col0
    if #insert_lines == 1 then
      new_row0 = target_row
      new_col0 = target_col + #insert_lines[1]
    else
      new_row0 = target_row + #insert_lines - 1
      new_col0 = #insert_lines[#insert_lines]
    end
    local line_after = vim.api.nvim_buf_get_lines(buf, new_row0, new_row0 + 1, false)[1] or ""
    at_eol = (new_col0 >= #line_after)
    if vim.api.nvim_get_current_buf() == buf then
      local max_col = (vim.fn.mode():sub(1, 1) == "i") and #line_after or math.max(0, #line_after - 1)
      vim.api.nvim_win_set_cursor(0, { new_row0 + 1, math.min(new_col0, max_col) })
    end
    inserted = true
  end, false)

  if not inserted then
    return false
  end
  if enter_insert and vim.api.nvim_get_current_buf() == buf then
    if vim.fn.mode():sub(1, 1) ~= "i" then
      vim.cmd(at_eol and "startinsert!" or "startinsert")
    end
  end
  require("nvsh.lsp").request_prompt_diagnostics(sess, false)
  return true
end


local function effective_shiftwidth(buf)
  local sw = vim.bo[buf].shiftwidth
  if not sw or sw <= 0 then
    sw = vim.bo[buf].tabstop
  end
  if not sw or sw <= 0 then
    sw = 2
  end
  return sw
end


local function scroll_active_prompt_to_top(sess)
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  local ap = find_block_by_id(sess, sess.active_prompt_id)
  if not ap then
    return
  end
  local ps = get_block_range(sess, ap)
  if not ps then
    return
  end
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
      vim.api.nvim_win_call(win, function()
        local saved_scrolloff = vim.wo[win].scrolloff
        vim.wo[win].scrolloff = 0
        local cur = vim.api.nvim_win_get_cursor(win)
        local in_prompt = (cur[1] - 1) >= ps
        local prompt_line = vim.api.nvim_buf_get_lines(buf, ps, ps + 1, false)[1] or ""
        vim.api.nvim_win_set_cursor(win, { ps + 1, math.min(cur[2], #prompt_line) })
        vim.cmd("normal! zt")
        if in_prompt and (cur[1] - (ps + 1)) < vim.api.nvim_win_get_height(win) then
          pcall(vim.api.nvim_win_set_cursor, win, cur)
        end
        vim.wo[win].scrolloff = saved_scrolloff
      end)
    end
  end
end


M.get_block_range = get_block_range
M.set_block_marks = set_block_marks
M.find_block_at = find_block_at
M.find_block_by_id = find_block_by_id
M.refresh_prompt_prefix = refresh_prompt_prefix
M.snapshot_current_prompt = snapshot_current_prompt
M.apply_history_prompt_extmarks = apply_history_prompt_extmarks
M.sync_active_prompt_end = sync_active_prompt_end
M.restore_immutable_history_if_tampered = restore_immutable_history_if_tampered
M.in_readonly_zone = in_readonly_zone
M.update_modifiable = update_modifiable
M.with_modifiable = with_modifiable
M.highlight_command_block = highlight_command_block
M.extract_block_command = extract_block_command
M.build_exec_meta = build_exec_meta
M.invoke_decorator = invoke_decorator
M.create_prompt_at_bottom = create_prompt_at_bottom
M.focus_prompt = focus_prompt
M.remove_block_at = remove_block_at
M.load_text_into_active_prompt = load_text_into_active_prompt
M.insert_text_into_active_prompt = insert_text_into_active_prompt
M.scroll_active_prompt_to_top = scroll_active_prompt_to_top
M.effective_shiftwidth = effective_shiftwidth

return M
