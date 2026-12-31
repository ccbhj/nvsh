local S = require("nvsh.state")
local prompt = require("nvsh.prompt")

local find_other_non_floating_window = S.find_other_non_floating_window
local safe_rpcnotify = S.safe_rpcnotify
local safe_rpcrequest = S.safe_rpcrequest
local with_window_policy_suppressed = S.with_window_policy_suppressed

local submit_text_as_new_block = prompt.submit_text_as_new_block

local M = {}

-- ============================================================================
-- History Buffer (nvsh://history)
-- ============================================================================

local function encode_history_entry(entry)
  return (tostring(entry or ""):gsub("\r\n", "\n"):gsub("\\", "\\\\"):gsub("\n", "\\n"))
end

local function decode_history_entry(line)
  local s = tostring(line or "")
  local out = {}
  local i = 1
  local len = #s
  while i <= len do
    local ch = s:sub(i, i)
    if ch == "\\" and i < len then
      local nxt = s:sub(i + 1, i + 1)
      if nxt == "n" then
        out[#out + 1] = "\n"
        i = i + 2
      elseif nxt == "\\" then
        out[#out + 1] = "\\"
        i = i + 2
      else
        out[#out + 1] = ch
        i = i + 1
      end
    else
      out[#out + 1] = ch
      i = i + 1
    end
  end
  return table.concat(out)
end

local function collect_history_entries(hbuf)
  local raw = vim.api.nvim_buf_get_lines(hbuf, 0, -1, false)
  local entries = {}
  for _, line in ipairs(raw) do
    local trimmed = vim.trim(line)
    if trimmed ~= "" then
      table.insert(entries, decode_history_entry(line))
    end
  end
  return entries
end

local function sync_history_buffer(hbuf)
  if S.history_internal_edit or not vim.api.nvim_buf_is_valid(hbuf) then
    return
  end
  local entries = collect_history_entries(hbuf)
  vim.bo[hbuf].modified = false
  safe_rpcnotify("nvsh_history_sync", entries)
end

local function find_dispatch_session()
  if S.last_session_buf and S.sessions[S.last_session_buf] and vim.api.nvim_buf_is_valid(S.last_session_buf) then
    return S.sessions[S.last_session_buf]
  end
  for b, s in pairs(S.sessions) do
    if vim.api.nvim_buf_is_valid(b) and not s.exited then
      return s
    end
  end
  return nil
end

local function open_history_buffer()
  local ok, entries = safe_rpcrequest("nvsh_history_list")
  if not ok or type(entries) ~= "table" then
    entries = {}
  end

  local lines = {}
  for i, entry in ipairs(entries) do
    lines[i] = encode_history_entry(entry)
  end

  if not S.history_buf or not vim.api.nvim_buf_is_valid(S.history_buf) then
    S.history_buf = vim.api.nvim_create_buf(true, true)
    vim.bo[S.history_buf].buftype = "acwrite"
    vim.bo[S.history_buf].bufhidden = "hide"
    vim.bo[S.history_buf].swapfile = false
    vim.bo[S.history_buf].filetype = "nvsh_history"
    pcall(vim.api.nvim_buf_set_name, S.history_buf, "nvsh://history")

    local hgroup = vim.api.nvim_create_augroup("NvshHistoryBuffer", { clear = true })
    vim.api.nvim_create_autocmd("BufWriteCmd", {
      group = hgroup,
      buffer = S.history_buf,
      callback = function(ev)
        sync_history_buffer(ev.buf)
      end,
    })
    vim.api.nvim_create_autocmd("TextChanged", {
      group = hgroup,
      buffer = S.history_buf,
      callback = function(ev)
        sync_history_buffer(ev.buf)
      end,
    })

    vim.keymap.set("n", "<CR>", function()
      local line = vim.api.nvim_get_current_line()
      if vim.trim(line) == "" then
        return
      end
      local target_sess = find_dispatch_session()
      if not target_sess or target_sess.lifecycle ~= "idle" or target_sess.exited then
        return
      end
      local command_text = decode_history_entry(line)
      -- Close history split if multiple windows exist, otherwise switch directly.
      local cur_win = vim.api.nvim_get_current_win()
      if #vim.api.nvim_tabpage_list_wins(0) > 1 then
        pcall(vim.api.nvim_win_close, cur_win, false)
      end
      -- Focus an existing non-floating window displaying target_sess.buf (across all tabs)
      -- or open it in current window when hidden.
      local existing_win = find_other_non_floating_window(target_sess.buf, nil)
      if existing_win then
        vim.api.nvim_set_current_win(existing_win)
      else
        vim.api.nvim_win_set_buf(0, target_sess.buf)
      end
      submit_text_as_new_block(target_sess, command_text, nil, nil)
    end, { buffer = S.history_buf, silent = true })

    vim.keymap.set("n", "q", function()
      if #vim.api.nvim_tabpage_list_wins(0) > 1 then
        pcall(vim.api.nvim_win_close, 0, false)
      else
        local target_sess = find_dispatch_session()
        if target_sess then
          local existing_win = find_other_non_floating_window(target_sess.buf, nil)
          if existing_win then
            vim.api.nvim_set_current_win(existing_win)
          else
            vim.api.nvim_win_set_buf(0, target_sess.buf)
          end
        end
      end
    end, { buffer = S.history_buf, silent = true })
  end

  S.history_internal_edit = true
  vim.bo[S.history_buf].modifiable = true
  vim.api.nvim_buf_set_lines(S.history_buf, 0, -1, false, lines)
  vim.bo[S.history_buf].modified = false
  S.history_internal_edit = false

  -- Reuse existing window showing history_buf if already visible in current tab.
  local hwin = nil
  for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    if vim.api.nvim_win_get_buf(w) == S.history_buf then
      hwin = w
      break
    end
  end
  if hwin then
    vim.api.nvim_set_current_win(hwin)
  else
    with_window_policy_suppressed(function()
      vim.cmd("botright 10split")
      vim.api.nvim_win_set_buf(0, S.history_buf)
    end)
  end

  local lc = vim.api.nvim_buf_line_count(S.history_buf)
  if lc > 0 then
    vim.api.nvim_win_set_cursor(0, { lc, 0 })
  end
end


M.encode_history_entry = encode_history_entry
M.decode_history_entry = decode_history_entry
M.collect_history_entries = collect_history_entries
M.sync_history_buffer = sync_history_buffer
M.find_dispatch_session = find_dispatch_session
M.open_history_buffer = open_history_buffer

return M
