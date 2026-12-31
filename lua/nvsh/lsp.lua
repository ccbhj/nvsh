local S = require("nvsh.state")
local blocks = require("nvsh.blocks")

local safe_rpcnotify = S.safe_rpcnotify
local find_block_by_id = blocks.find_block_by_id
local get_block_range = blocks.get_block_range
local refresh_prompt_prefix = blocks.refresh_prompt_prefix
local sync_active_prompt_end = blocks.sync_active_prompt_end
local effective_shiftwidth = blocks.effective_shiftwidth

local M = {}

-- LSP semantic token legend — must stay 1-to-1 with `src/shell/lsp/semantic_tokens.rs`.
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
local SEMANTIC_TOKEN_MODIFIERS = {
  "defaultLibrary",
  "unknown",
}

local clear_lsp_diagnostics
local request_prompt_diagnostics
local request_lsp_on_type_format
local start_session_lsp
local stop_session_lsp
local reconcile_session_lsp

-- ============================================================================
-- Active Prompt In-Process Neovim LSP Client (Prompt LSP)
-- ============================================================================

local function get_active_prompt_slice(sess)
  if
    not sess
    or sess.destroyed
    or sess.lifecycle ~= "idle"
    or sess.history_tampered
    or not sess.active_prompt_id
  then
    return nil
  end
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return nil
  end
  sync_active_prompt_end(sess)
  local ap = find_block_by_id(sess, sess.active_prompt_id)
  if not ap then
    return nil
  end
  local ps, pe = get_block_range(sess, ap)
  if not ps then
    return nil
  end
  local lines = vim.api.nvim_buf_get_lines(buf, ps, pe + 1, false)
  return ps, pe, lines, table.concat(lines, "\n"), ap.id
end

local function get_active_prompt_start(sess)
  if not sess or not sess.active_prompt_id then
    return nil
  end
  local ap = find_block_by_id(sess, sess.active_prompt_id)
  if not ap then
    return nil
  end
  return (get_block_range(sess, ap))
end

local function next_lsp_req_id(sess)
  sess.lsp.next_req_id = sess.lsp.next_req_id + 1
  return sess.lsp.next_req_id
end

local function publish_lsp_diagnostics(sess, diagnostics)
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if sess.lsp.dispatchers and sess.lsp.client_id then
    pcall(sess.lsp.dispatchers.notification, "textDocument/publishDiagnostics", {
      uri = vim.uri_from_bufnr(buf),
      diagnostics = diagnostics or {},
    })
  end
end

clear_lsp_diagnostics = function(sess)
  if not sess or not sess.lsp then
    return
  end
  sess.lsp.diag_seq = sess.lsp.diag_seq + 1
  sess.lsp.last_diag_key = nil
  sess.lsp.last_on_type_key = nil
  sess.lsp.on_type_seq_by_row = {}
  sess.lsp.pending_open_line_format = false
  sess.lsp.last_semantic_tokens = nil
  local pending = sess.lsp.pending
  sess.lsp.pending = {}
  for req_id, entry in pairs(pending) do
    if entry.kind == "complete" and entry.callback then
      pcall(entry.callback, nil, { isIncomplete = false, items = {} }, req_id)
    elseif entry.kind == "hover" and entry.callback then
      pcall(entry.callback, nil, nil, req_id)
    elseif entry.kind == "edits" and entry.callback then
      pcall(entry.callback, nil, {}, req_id)
    elseif entry.kind == "semantic_tokens" and entry.callback then
      pcall(entry.callback, nil, { data = {} }, req_id)
    end
    if entry.notify_reply then
      pcall(entry.notify_reply, req_id)
    end
  end
  publish_lsp_diagnostics(sess, {})
end

local function formatting_options(buf, params)
  local opts = params and params.options
  local tab_size = (opts and tonumber(opts.tabSize)) or effective_shiftwidth(buf)
  local insert_spaces
  if opts and opts.insertSpaces ~= nil then
    insert_spaces = opts.insertSpaces == true
  else
    insert_spaces = vim.bo[buf].expandtab
  end
  return tab_size, insert_spaces
end

local BASH_CLOSING_TOKENS = {
  fi = true,
  done = true,
  esac = true,
  ["else"] = true,
  elif = true,
  ["}"] = true,
  [")"] = true,
}

request_lsp_on_type_format = function(sess, row0, col0, ch, move_cursor_after_indent)
  if not sess or sess.destroyed or sess.lifecycle ~= "idle" or not sess.active_prompt_id then
    return
  end
  if not S.user_config.lsp.enabled or not sess.lsp or not sess.lsp.client_id then
    return
  end
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  local client = vim.lsp.get_client_by_id(sess.lsp.client_id)
  if not client then
    return
  end

  local expected_ap_id = sess.active_prompt_id
  local req_tick = vim.api.nvim_buf_get_changedtick(buf)
  sess.lsp.on_type_seq_by_row = sess.lsp.on_type_seq_by_row or {}
  local req_seq = (sess.lsp.on_type_seq_by_row[row0] or 0) + 1
  sess.lsp.on_type_seq_by_row[row0] = req_seq

  client:request("textDocument/onTypeFormatting", {
    textDocument = { uri = vim.uri_from_bufnr(buf) },
    position = { line = row0, character = math.max(0, col0 or 0) },
    ch = ch,
    options = {
      tabSize = effective_shiftwidth(buf),
      insertSpaces = vim.bo[buf].expandtab,
    },
  }, function(err, res)
    if err or type(res) ~= "table" or #res == 0 then
      return
    end
    if
      sess.destroyed
      or not vim.api.nvim_buf_is_valid(buf)
      or sess.lifecycle ~= "idle"
      or sess.active_prompt_id ~= expected_ap_id
      or (sess.lsp.on_type_seq_by_row and sess.lsp.on_type_seq_by_row[row0] ~= req_seq)
    then
      return
    end
    local ps, pe = get_active_prompt_slice(sess)
    if not ps or row0 < ps or row0 > pe then
      return
    end

    if vim.api.nvim_buf_get_changedtick(buf) ~= req_tick then
      return
    end
    local valid_edits = {}
    for _, edit in ipairs(res) do
      local r = edit and edit.range
      if r and r.start and r["end"] and r.start.line >= ps and r["end"].line <= pe then
        table.insert(valid_edits, edit)
      end
    end
    if #valid_edits == 0 then
      return
    end

    local cur_win = (vim.api.nvim_get_current_buf() == buf) and vim.api.nvim_get_current_win() or nil
    local target_row1, target_col = nil, nil
    if move_cursor_after_indent and cur_win then
      local cur = vim.api.nvim_win_get_cursor(cur_win)
      if cur[1] - 1 == row0 then
        target_row1 = cur[1]
        local col_after = cur[2]
        for _, edit in ipairs(valid_edits) do
          local r = edit.range
          if r.start.line == row0 and r["end"].line == row0 then
            local sc = r.start.character or 0
            local ec = r["end"].character or sc
            local nt = edit.newText or ""
            if cur[2] >= ec then
              col_after = col_after + (#nt - (ec - sc))
            elseif cur[2] >= sc then
              col_after = sc + #nt
            end
          end
        end
        target_col = math.max(0, col_after)
      end
    end

    sess.lsp.applying_on_type = true
    local ok = pcall(vim.lsp.util.apply_text_edits, valid_edits, buf, client.offset_encoding or "utf-8")
    sess.lsp.applying_on_type = false
    if not ok then
      return
    end

    sync_active_prompt_end(sess)
    refresh_prompt_prefix(sess)

    if target_row1 and target_col and cur_win and vim.api.nvim_win_is_valid(cur_win) then
      local updated_line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""
      local is_insert = vim.fn.mode():sub(1, 1) == "i"
      local max_col = is_insert and #updated_line or math.max(0, #updated_line - 1)
      pcall(vim.api.nvim_win_set_cursor, cur_win, { target_row1, math.min(target_col, max_col) })
    end

    local final_line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""
    sess.lsp.last_on_type_key = string.format("%d:%d:%s", expected_ap_id, row0, final_line)
    request_prompt_diagnostics(sess, false)
  end, buf)
end

local function maybe_trigger_closing_on_type_format(sess)
  if not S.user_config.lsp.enabled or not sess.lsp or not sess.lsp.client_id then
    return
  end
  local buf = sess.buf
  if vim.api.nvim_get_current_buf() ~= buf then
    return
  end
  local ps, pe = get_active_prompt_slice(sess)
  if not ps then
    return
  end
  local cursor = vim.api.nvim_win_get_cursor(0)
  local row0 = cursor[1] - 1
  local col = cursor[2]
  if row0 <= ps or row0 > pe then
    sess.lsp.last_on_type_key = nil
    return
  end
  local cur_line = vim.api.nvim_buf_get_lines(buf, row0, row0 + 1, false)[1] or ""
  if not cur_line:match("^%s+") then
    sess.lsp.last_on_type_key = nil
    return
  end
  local before_cursor = cur_line:sub(1, col)
  local _, token = before_cursor:match("^(%s+)(%S+)$")
  if not token or not BASH_CLOSING_TOKENS[token] or not cur_line:sub(col + 1):match("^%s*$") then
    sess.lsp.last_on_type_key = nil
    return
  end
  local key = string.format("%d:%d:%s", sess.active_prompt_id, row0, cur_line)
  if sess.lsp.last_on_type_key == key then
    return
  end
  sess.lsp.last_on_type_key = key
  request_lsp_on_type_format(sess, row0, col, token:sub(-1), true)
end

request_prompt_diagnostics = function(sess, force)
  if not sess or sess.destroyed or sess.internal_edit or not sess.lsp then
    return
  end
  if not S.user_config.lsp.enabled or not sess.lsp.client_id or not sess.lsp.dispatchers then
    return
  end
  local ps, pe, lines, text, ap_id = get_active_prompt_slice(sess)
  if not ps then
    return
  end
  local cur_line = pe - ps
  local cur_col = #(lines[#lines] or "")
  if vim.api.nvim_get_current_buf() == sess.buf then
    local cur = vim.api.nvim_win_get_cursor(0)
    local row0 = cur[1] - 1
    if row0 >= ps and row0 <= pe then
      cur_line = row0 - ps
      cur_col = math.max(0, cur[2])
    end
  end
  local key = string.format(
    "%d\0%s\0%d\0%d\0%d\0%s",
    ap_id,
    sess.cwd or "",
    sess.lsp.state_gen or 0,
    cur_line,
    cur_col,
    text
  )
  if not force and sess.lsp.last_diag_key == key then
    return
  end
  sess.lsp.last_diag_key = key
  sess.lsp.diag_seq = sess.lsp.diag_seq + 1
  local diag_seq = sess.lsp.diag_seq
  if S.chan_id == nil then
    return
  end
  local req_id = next_lsp_req_id(sess)
  sess.lsp.pending[req_id] = {
    kind = "diagnose",
    ap_id = ap_id,
    ps = ps,
    diag_seq = diag_seq,
  }
  safe_rpcnotify("nvsh_lsp_request", sess.buf, req_id, "diagnose", {
    text,
    cur_line,
    cur_col,
  })
end

stop_session_lsp = function(sess)
  if not sess or not sess.lsp then
    return
  end
  local cid = sess.lsp.client_id
  clear_lsp_diagnostics(sess)
  sess.lsp.client_id = nil
  sess.lsp.dispatchers = nil
  if cid then
    if vim.api.nvim_buf_is_valid(sess.buf) then
      pcall(vim.lsp.completion.enable, false, cid, sess.buf)
    end
    local client = vim.lsp.get_client_by_id(cid)
    if client then
      pcall(function()
        client:stop(true)
      end)
    end
  end
end

start_session_lsp = function(sess)
  if not sess or sess.destroyed or not S.user_config.lsp.enabled then
    return
  end
  local buf = sess.buf
  if not vim.api.nvim_buf_is_valid(buf) then
    return
  end
  if sess.lsp.client_id and vim.lsp.get_client_by_id(sess.lsp.client_id) then
    return
  end

  local client_id = vim.lsp.start({
    name = "nvsh_lsp",
    root_dir = sess.cwd,
    flags = {
      debounce_text_changes = 10,
    },
    cmd = function(dispatchers)
      sess.lsp.dispatchers = dispatchers
      local closing = false
      return {
        request = function(method, params, callback, notify_reply_callback)
          local function reply(req_id, err, result)
            if callback then
              pcall(callback, err, result, req_id)
            end
            if notify_reply_callback then
              pcall(notify_reply_callback, req_id)
            end
          end

          if method == "initialize" then
            local req_id = next_lsp_req_id(sess)
            reply(req_id, nil, {
              capabilities = {
                positionEncoding = "utf-8",
                textDocumentSync = { openClose = true, change = 1 },
                completionProvider = { triggerCharacters = { "/", "$", "-", ".", " " } },
                hoverProvider = true,
                documentFormattingProvider = true,
                documentRangeFormattingProvider = true,
                documentOnTypeFormattingProvider = {
                  firstTriggerCharacter = "\n",
                  moreTriggerCharacter = { "i", "e", "c", "f", "}", ")" },
                },
                semanticTokensProvider = {
                  legend = {
                    tokenTypes = SEMANTIC_TOKEN_TYPES,
                    tokenModifiers = SEMANTIC_TOKEN_MODIFIERS,
                  },
                  full = true,
                },
              },
            })
            return true, req_id
          elseif method == "shutdown" then
            local req_id = next_lsp_req_id(sess)
            reply(req_id, nil, vim.NIL)
            return true, req_id
          elseif method == "textDocument/completion" then
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local pos = params and params.position
            local req_id = next_lsp_req_id(sess)
            if not ps or not pos or pos.line < ps or pos.line > pe or S.chan_id == nil then
              reply(req_id, nil, { isIncomplete = false, items = {} })
              return true, req_id
            end
            sess.lsp.pending[req_id] = {
              kind = "complete",
              ap_id = ap_id,
              ps = ps,
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "complete", {
              text,
              pos.line - ps,
              math.max(0, pos.character or 0),
            })
            return true, req_id
          elseif method == "textDocument/hover" then
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local pos = params and params.position
            local req_id = next_lsp_req_id(sess)
            if not ps or not pos or pos.line < ps or pos.line > pe or S.chan_id == nil then
              reply(req_id, nil, nil)
              return true, req_id
            end
            sess.lsp.pending[req_id] = {
              kind = "hover",
              ap_id = ap_id,
              ps = ps,
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "hover", {
              text,
              pos.line - ps,
              math.max(0, pos.character or 0),
            })
            return true, req_id
          elseif method == "textDocument/formatting" then
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local req_id = next_lsp_req_id(sess)
            local cursor_outside = false
            if ps and vim.api.nvim_get_current_buf() == buf then
              local cur_row0 = vim.api.nvim_win_get_cursor(0)[1] - 1
              cursor_outside = cur_row0 < ps or cur_row0 > pe
            end
            if not ps or cursor_outside or S.chan_id == nil then
              reply(req_id, nil, {})
              return true, req_id
            end
            local tab_size, insert_spaces = formatting_options(buf, params)
            local req_tick = vim.api.nvim_buf_get_changedtick(buf)
            sess.lsp.pending[req_id] = {
              kind = "edits",
              ap_id = ap_id,
              ps = ps,
              req_tick = req_tick,
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "format", {
              text,
              tab_size,
              insert_spaces,
            })
            return true, req_id
          elseif method == "textDocument/rangeFormatting" then
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local req_id = next_lsp_req_id(sess)
            local range = params and params.range
            if
              not ps
              or S.chan_id == nil
              or (range and (range["end"].line < ps or range.start.line > pe))
            then
              reply(req_id, nil, {})
              return true, req_id
            end
            local tab_size, insert_spaces = formatting_options(buf, params)
            local req_tick = vim.api.nvim_buf_get_changedtick(buf)
            sess.lsp.pending[req_id] = {
              kind = "edits",
              ap_id = ap_id,
              ps = ps,
              req_tick = req_tick,
              range_start = range and range.start.line or nil,
              range_end = range and range["end"].line or nil,
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "format", {
              text,
              tab_size,
              insert_spaces,
            })
            return true, req_id
          elseif method == "textDocument/onTypeFormatting" then
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local pos = params and params.position
            local req_id = next_lsp_req_id(sess)
            if not ps or not pos or pos.line < ps or pos.line > pe or S.chan_id == nil then
              reply(req_id, nil, {})
              return true, req_id
            end
            local tab_size, insert_spaces = formatting_options(buf, params)
            local ch = type(params and params.ch) == "string" and params.ch or ""
            local req_tick = vim.api.nvim_buf_get_changedtick(buf)
            sess.lsp.pending[req_id] = {
              kind = "edits",
              ap_id = ap_id,
              ps = ps,
              req_tick = req_tick,
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "on_type_format", {
              text,
              pos.line - ps,
              math.max(0, pos.character or 0),
              ch,
              tab_size,
              insert_spaces,
            })
            return true, req_id
          elseif method == "textDocument/semanticTokens/full" then
            if sess.internal_edit then
              local req_id = next_lsp_req_id(sess)
              reply(req_id, nil, { data = {} })
              return true, req_id
            end
            local ps, pe, _, text, ap_id = get_active_prompt_slice(sess)
            local req_id = next_lsp_req_id(sess)
            if not ps or S.chan_id == nil then
              reply(req_id, nil, { data = {} })
              return true, req_id
            end
            local cursor_line = vim.NIL
            local cursor_col = vim.NIL
            if vim.api.nvim_get_current_buf() == buf then
              local cur = vim.api.nvim_win_get_cursor(0)
              local row0 = cur[1] - 1
              if row0 >= ps and row0 <= pe then
                cursor_line = row0 - ps
                cursor_col = cur[2]
              end
            end
            sess.lsp.pending[req_id] = {
              kind = "semantic_tokens",
              ap_id = ap_id,
              ps = ps,
              req_tick = vim.api.nvim_buf_get_changedtick(buf),
              callback = callback,
              notify_reply = notify_reply_callback,
            }
            safe_rpcnotify("nvsh_lsp_request", buf, req_id, "semantic_tokens", {
              text,
              cursor_line,
              cursor_col,
            })
            return true, req_id
          end
          local req_id = next_lsp_req_id(sess)
          reply(req_id, nil, nil)
          return true, req_id
        end,
        notify = function(method, params)
          if method == "exit" then
            closing = true
            dispatchers.on_exit(0, 0)
          elseif method == "$/cancelRequest" then
            local id = params and params.id
            if id and sess.lsp.pending[id] then
              sess.lsp.pending[id] = nil
            end
          elseif method == "textDocument/didOpen" then
            request_prompt_diagnostics(sess, true)
          elseif method == "textDocument/didChange" then
            request_prompt_diagnostics(sess, false)
          end
          return true
        end,
        is_closing = function()
          return closing
        end,
        terminate = function()
          if not closing then
            closing = true
            dispatchers.on_exit(0, 0)
          end
        end,
      }
    end,
    on_attach = function(client, bufnr)
      sess.lsp.client_id = client.id
      if vim.api.nvim_buf_is_valid(bufnr) then
        if
          not S.option_was_set("completeopt", { scope = "global" })
          and not S.option_was_set("completeopt", { buf = bufnr })
        then
          vim.bo[bufnr].completeopt = "menuone,noselect"
        end
        vim.bo[bufnr].omnifunc = "v:lua.vim.lsp.omnifunc"
        vim.bo[bufnr].formatexpr = "v:lua.vim.lsp.formatexpr()"
        pcall(vim.lsp.completion.enable, true, client.id, bufnr, {
          autotrigger = S.user_config.lsp.autotrigger,
        })
        local function apply_st_debounce()
          local st = vim.lsp.semantic_tokens.__STHighlighter
          if st and st.active and st.active[bufnr] then
            st.active[bufnr].debounce = 10
          end
        end
        if type(vim.lsp.semantic_tokens._start) == "function" then
          pcall(vim.lsp.semantic_tokens._start, bufnr, client.id, 10)
        elseif type(vim.lsp.semantic_tokens.enable) == "function" then
          pcall(vim.lsp.semantic_tokens.enable, true, { bufnr = bufnr, client_id = client.id })
        end
        apply_st_debounce()
        -- Neovim 0.13 initializes Capability instances in a vim.schedule queued AFTER on_attach,
        -- so a nested vim.schedule guarantees STHighlighter.active[bufnr] exists before setting debounce.
        vim.schedule(function()
          apply_st_debounce()
          vim.schedule(apply_st_debounce)
        end)
      end
    end,
  }, {
    bufnr = buf,
    reuse_client = function()
      return false
    end,
  })

  if client_id then
    sess.lsp.client_id = client_id
  end
end

reconcile_session_lsp = function(sess)
  if not sess or sess.destroyed or not vim.api.nvim_buf_is_valid(sess.buf) then
    return
  end
  if not S.user_config.lsp.enabled then
    stop_session_lsp(sess)
    return
  end
  local cid = sess.lsp.client_id
  if not cid or not vim.lsp.get_client_by_id(cid) then
    start_session_lsp(sess)
    return
  end
  pcall(vim.lsp.completion.enable, false, cid, sess.buf)
  pcall(vim.lsp.completion.enable, true, cid, sess.buf, {
    autotrigger = S.user_config.lsp.autotrigger,
  })
end


M.SEMANTIC_TOKEN_TYPES = SEMANTIC_TOKEN_TYPES
M.SEMANTIC_TOKEN_MODIFIERS = SEMANTIC_TOKEN_MODIFIERS
M.get_active_prompt_slice = get_active_prompt_slice
M.get_active_prompt_start = get_active_prompt_start
M.next_lsp_req_id = next_lsp_req_id
M.publish_lsp_diagnostics = publish_lsp_diagnostics
M.clear_lsp_diagnostics = clear_lsp_diagnostics
M.request_prompt_diagnostics = request_prompt_diagnostics
M.formatting_options = formatting_options
M.request_lsp_on_type_format = request_lsp_on_type_format
M.maybe_trigger_closing_on_type_format = maybe_trigger_closing_on_type_format
M.start_session_lsp = start_session_lsp
M.stop_session_lsp = stop_session_lsp
M.reconcile_session_lsp = reconcile_session_lsp

return M
