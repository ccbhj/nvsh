local S = {}

S.chan_id = nil
S.initial_cwd = nil

S.ns_blocks = vim.api.nvim_create_namespace("nvsh_blocks")
S.ns_ansi = vim.api.nvim_create_namespace("nvsh_ansi")
S.ns_meta = vim.api.nvim_create_namespace("nvsh_meta")
S.ns_prompt_prefix = vim.api.nvim_create_namespace("nvsh_prompt_prefix")
S.ns_history_prompt = vim.api.nvim_create_namespace("nvsh_history_prompt")
S.main_group = vim.api.nvim_create_augroup("NvshCore", { clear = true })

S.sessions = {}
S.session_seq = 0
S.diff_seq = 0
S.active_session_buf = nil
S.last_session_buf = nil
S.hl_cache = {}
S.internal_dir_change = false
S.suppress_buf_enter = false
S.quit_notified = false
S.history_buf = nil
S.history_internal_edit = false

-- Cohesive pane-as-session window policy state (ADR-0001):
-- enforces <= 1 non-floating window per Session Buffer, auto-spawns sessions
-- on no-file splits/tabs from a Session Buffer, and destroys sessions when
-- their last non-floating window closes.
S.window_policy = {
  suppress_depth = 0,
  pending_windows = {},
  reconcile_scheduled = false,
}

S.user_config = {
  decorate_execution = nil,
  statusline = true,
  lsp = {
    enabled = true,
    autotrigger = true,
  },
  shell = {
    rc = false,
  },
}

function S.init(chan_id, initial_cwd)
  S.chan_id = chan_id
  S.initial_cwd = initial_cwd
end

local function safe_rpcnotify(method, ...)
  if S.chan_id == nil then
    return
  end
  pcall(vim.rpcnotify, S.chan_id, method, ...)
end

local function safe_rpcrequest(method, ...)
  if S.chan_id == nil then
    return false, nil
  end
  return pcall(vim.rpcrequest, S.chan_id, method, ...)
end

local function emit_user_event(pattern, data)
  pcall(vim.api.nvim_exec_autocmds, "User", {
    pattern = pattern,
    data = data,
    modeline = false,
  })
end

local function normalize_dir(dir)
  if type(dir) ~= "string" or dir == "" then
    return nil
  end
  local expanded = vim.fn.fnamemodify(dir, ":p")
  if expanded ~= "/" then
    expanded = expanded:gsub("/+$", "")
  end
  return expanded
end

local function resolve_initial_cwd(dir)
  local norm = normalize_dir(dir)
  if norm and vim.fn.isdirectory(norm) == 1 then
    return norm
  end
  local global_cwd = vim.fn.getcwd(-1, -1)
  if type(global_cwd) == "string" and global_cwd ~= "" then
    return global_cwd
  end
  return vim.fn.getcwd()
end

local function normalize_rc_specs(rc_cfg)
  if rc_cfg == nil or rc_cfg == false or rc_cfg == vim.NIL or rc_cfg == "" then
    return {}
  end
  if rc_cfg == true then
    return { { path = "~/.bashrc", optional = true } }
  end
  if type(rc_cfg) == "string" then
    return { { path = rc_cfg, optional = false } }
  end
  if type(rc_cfg) == "table" then
    local specs = {}
    for _, entry in ipairs(rc_cfg) do
      if type(entry) == "string" and entry ~= "" then
        table.insert(specs, { path = entry, optional = false })
      elseif type(entry) == "table" and type(entry.path) == "string" and entry.path ~= "" then
        table.insert(specs, { path = entry.path, optional = entry.optional == true })
      end
    end
    return specs
  end
  return {}
end

local function is_floating_win(win)
  if not win or not vim.api.nvim_win_is_valid(win) then
    return false
  end
  local cfg = vim.api.nvim_win_get_config(win)
  return type(cfg.relative) == "string" and cfg.relative ~= ""
end

local function find_other_non_floating_window(buf, exclude_win)
  for _, w in ipairs(vim.api.nvim_list_wins()) do
    if w ~= exclude_win and vim.api.nvim_win_is_valid(w) and not is_floating_win(w) then
      if vim.api.nvim_win_get_buf(w) == buf then
        return w
      end
    end
  end
  return nil
end

local function count_non_floating_wins()
  local count = 0
  for _, w in ipairs(vim.api.nvim_list_wins()) do
    if vim.api.nvim_win_is_valid(w) and not is_floating_win(w) then
      count = count + 1
    end
  end
  return count
end

local function is_blank_unnamed_buffer(buf)
  if not buf or not vim.api.nvim_buf_is_valid(buf) or S.sessions[buf] or buf == S.history_buf then
    return false
  end
  if vim.api.nvim_buf_get_name(buf) ~= "" then
    return false
  end
  if vim.bo[buf].buftype ~= "" then
    return false
  end
  if vim.bo[buf].modified then
    return false
  end
  if vim.api.nvim_buf_line_count(buf) ~= 1 then
    return false
  end
  local first = vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1] or ""
  return first == ""
end

local function with_window_policy_suppressed(fn)
  S.window_policy.suppress_depth = S.window_policy.suppress_depth + 1
  local ok, r1, r2 = pcall(fn)
  S.window_policy.suppress_depth = math.max(0, S.window_policy.suppress_depth - 1)
  if not ok then
    error(r1)
  end
  return r1, r2
end

local function sanitize_line(text)
  return (tostring(text or ""):gsub("[\r\n]", " "))
end


local function sync_window_lcd_for_win(win, cwd)
  if not vim.api.nvim_win_is_valid(win) then
    return
  end
  if type(cwd) ~= "string" or cwd == "" or vim.fn.isdirectory(cwd) ~= 1 then
    return
  end
  vim.api.nvim_win_call(win, function()
    local cur = vim.fn.getcwd(0)
    if cur == cwd then
      return
    end
    S.internal_dir_change = true
    pcall(vim.cmd.lcd, cwd)
    S.internal_dir_change = false
  end)
end

local function sync_windows_for_session_cwd(buf, cwd)
  for _, win in ipairs(vim.api.nvim_list_wins()) do
    if vim.api.nvim_win_is_valid(win) and vim.api.nvim_win_get_buf(win) == buf then
      sync_window_lcd_for_win(win, cwd)
    end
  end
end

local function option_was_set(name, opts)
  local ok, info = pcall(vim.api.nvim_get_option_info2, name, opts)
  return ok and type(info) == "table" and info.was_set == true
end

local function configure_session_window(win)
  if not vim.api.nvim_win_is_valid(win) or vim.w[win].nvsh_window_configured then
    return
  end
  local statusline_was_set = option_was_set("statusline", { win = win })
  vim.w[win].nvsh_saved_wo = {
    wrap = vim.wo[win].wrap,
    number = vim.wo[win].number,
    relativenumber = vim.wo[win].relativenumber,
    signcolumn = vim.wo[win].signcolumn,
    foldcolumn = vim.wo[win].foldcolumn,
    scrolloff = vim.wo[win].scrolloff,
    fillchars = vim.wo[win].fillchars,
    foldmethod = vim.wo[win].foldmethod,
    foldexpr = vim.wo[win].foldexpr,
    foldtext = vim.wo[win].foldtext,
    statusline = vim.wo[win].statusline,
    statusline_was_set = statusline_was_set,
  }
  vim.w[win].nvsh_window_configured = true

  vim.wo[win].wrap = true
  vim.wo[win].number = false
  vim.wo[win].relativenumber = false
  vim.wo[win].signcolumn = "no"
  vim.wo[win].foldcolumn = "0"
  vim.wo[win].scrolloff = 0
  vim.api.nvim_win_call(win, function()
    vim.opt_local.fillchars:append({ eob = " " })
  end)
  vim.wo[win].foldmethod = "expr"
  vim.wo[win].foldexpr = "v:lua.nvsh_foldexpr(v:lnum)"
  vim.wo[win].foldtext = "v:lua.nvsh_foldtext()"
  if
    S.user_config.statusline ~= false
    and vim.o.laststatus ~= 0
    and vim.o.laststatus ~= 3
    and not option_was_set("statusline", { scope = "global" })
    and not statusline_was_set
  then
    vim.wo[win].statusline = "%!v:lua.nvsh_statusline()"
  end

  -- Keep new executions unfolded by default when user hasn't configured foldlevel/foldlevelstart,
  -- while respecting explicit user foldenable/foldlevel settings.
  if not vim.w[win].nvsh_fold_init then
    vim.w[win].nvsh_fold_init = true
    if vim.go.foldlevelstart == -1 and vim.go.foldlevel == 0 and vim.wo[win].foldlevel == 0 then
      vim.wo[win].foldlevel = 99
    end
  end
end

local function restore_non_session_window(win)
  if not vim.api.nvim_win_is_valid(win) or not vim.w[win].nvsh_window_configured then
    return
  end
  local saved = vim.w[win].nvsh_saved_wo
  if type(saved) == "table" then
    vim.wo[win].wrap = saved.wrap
    vim.wo[win].number = saved.number
    vim.wo[win].relativenumber = saved.relativenumber
    vim.wo[win].signcolumn = saved.signcolumn
    vim.wo[win].foldcolumn = saved.foldcolumn
    vim.wo[win].scrolloff = saved.scrolloff
    vim.wo[win].fillchars = saved.fillchars
    vim.wo[win].foldmethod = saved.foldmethod
    vim.wo[win].foldexpr = saved.foldexpr
    vim.wo[win].foldtext = saved.foldtext
    vim.wo[win].statusline = saved.statusline_was_set and saved.statusline or ""
  end
  vim.w[win].nvsh_saved_wo = nil
  vim.w[win].nvsh_window_configured = nil
  vim.w[win].nvsh_fold_init = nil
end


S.safe_rpcnotify = safe_rpcnotify
S.safe_rpcrequest = safe_rpcrequest
S.emit_user_event = emit_user_event
S.normalize_dir = normalize_dir
S.resolve_initial_cwd = resolve_initial_cwd
S.normalize_rc_specs = normalize_rc_specs
S.is_floating_win = is_floating_win
S.find_other_non_floating_window = find_other_non_floating_window
S.count_non_floating_wins = count_non_floating_wins
S.is_blank_unnamed_buffer = is_blank_unnamed_buffer
S.with_window_policy_suppressed = with_window_policy_suppressed
S.sanitize_line = sanitize_line
S.sync_window_lcd_for_win = sync_window_lcd_for_win
S.sync_windows_for_session_cwd = sync_windows_for_session_cwd
S.option_was_set = option_was_set
S.configure_session_window = configure_session_window
S.restore_non_session_window = restore_non_session_window

return S
