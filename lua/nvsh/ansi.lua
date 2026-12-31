local S = require("nvsh.state")

local M = {}

local function define_default_nvsh_hls()
  vim.api.nvim_set_hl(0, "NvshPromptPrefix", { fg = "#7dcfff", bold = true, default = true })
  vim.api.nvim_set_hl(0, "NvshCommandText", { fg = "#c0caf5", bold = true, default = true })
  vim.api.nvim_set_hl(0, "NvshFoldText", { fg = "#9aa5ce", italic = true, default = true })
  vim.api.nvim_set_hl(0, "@lsp.typemod.function.unknown.nvsh", { link = "DiagnosticError", default = true })
end

define_default_nvsh_hls()

local DEFAULT_ANSI_PALETTE = {
  [0] = "#15161e",
  [1] = "#f7768e",
  [2] = "#9ece6a",
  [3] = "#e0af68",
  [4] = "#7aa2f7",
  [5] = "#bb9af7",
  [6] = "#7dcfff",
  [7] = "#a9b1d6",
  [8] = "#565f89",
  [9] = "#ff7a93",
  [10] = "#b9f27c",
  [11] = "#ff9e64",
  [12] = "#89b4fa",
  [13] = "#c099ff",
  [14] = "#b4f9f8",
  [15] = "#c0caf5",
}

local function normalize_ansi_color(val)
  if type(val) ~= "number" then
    return nil
  end
  return val
end

local function color_cache_token(val)
  if val == nil then
    return "n"
  end
  if val < 0 then
    return "i" .. tostring(-val - 1)
  end
  return string.format("x%06x", val)
end

local function resolve_ansi16_hex(idx)
  local val = vim.g["terminal_color_" .. idx]
  if type(val) == "string" and val:match("^#%x%x%x%x%x%x$") then
    return val
  end
  return DEFAULT_ANSI_PALETTE[idx]
end

local function apply_ansi_color(opts, gui_key, cterm_key, val)
  if val == nil then
    return
  end
  if val < 0 then
    local idx = -val - 1
    if idx >= 0 and idx <= 15 then
      opts[gui_key] = resolve_ansi16_hex(idx)
      opts[cterm_key] = idx
    end
  else
    opts[gui_key] = string.format("#%06x", val)
  end
end

local function apply_ansi_hl(name, fg, bg, bold, italic, underline, strikethrough, dim)
  local opts = {
    bold = bold or false,
    italic = italic or false,
    underline = underline or false,
    strikethrough = strikethrough or false,
  }
  apply_ansi_color(opts, "fg", "ctermfg", fg)
  apply_ansi_color(opts, "bg", "ctermbg", bg)
  if dim and not opts.fg then
    opts.fg = resolve_ansi16_hex(8)
    opts.ctermfg = 8
  end
  vim.api.nvim_set_hl(0, name, opts)
end

local function ensure_ansi_hl(fg, bg, bold, italic, underline, strikethrough, dim)
  local fg_norm = normalize_ansi_color(fg)
  local bg_norm = normalize_ansi_color(bg)
  local b = bold and true or false
  local it = italic and true or false
  local ul = underline and true or false
  local st = strikethrough and true or false
  local dm = dim and true or false
  local key = string.format(
    "%s_%s_%d_%d_%d_%d_%d",
    color_cache_token(fg_norm),
    color_cache_token(bg_norm),
    b and 1 or 0,
    it and 1 or 0,
    ul and 1 or 0,
    st and 1 or 0,
    dm and 1 or 0
  )
  local existing = S.hl_cache[key]
  if existing then
    return existing.name
  end
  local name = "NvshAnsi_" .. key
  apply_ansi_hl(name, fg_norm, bg_norm, b, it, ul, st, dm)
  S.hl_cache[key] = {
    name = name,
    fg = fg_norm,
    bg = bg_norm,
    bold = b,
    italic = it,
    underline = ul,
    strikethrough = st,
    dim = dm,
  }
  return name
end

local function sync_transparent_bg()
  local normal = vim.api.nvim_get_hl(0, { name = "Normal", link = false })
  local is_transparent = (normal == nil or normal.bg == nil)
  S.safe_rpcnotify("nvsh_transparent_bg", is_transparent)
end

vim.api.nvim_create_autocmd("ColorScheme", {
  group = S.main_group,
  callback = function()
    define_default_nvsh_hls()
    for _, entry in pairs(S.hl_cache) do
      apply_ansi_hl(
        entry.name,
        entry.fg,
        entry.bg,
        entry.bold,
        entry.italic,
        entry.underline,
        entry.strikethrough,
        entry.dim
      )
    end
    sync_transparent_bg()
  end,
})


local function apply_line_ansi_spans(buf, base_row, texts, lines)
  for i, item in ipairs(lines) do
    local row0 = base_row + i - 1
    local line_len = #(texts[i] or "")
    local spans = type(item) == "table" and item[2] or nil
    if type(spans) == "table" then
      for _, sp in ipairs(spans) do
        local sc = math.max(0, math.min(sp[1] or 0, line_len))
        local ec = math.max(sc, math.min(sp[2] or sc, line_len))
        if ec > sc then
          local hl = ensure_ansi_hl(sp[3], sp[4], sp[5], sp[6], sp[7], sp[8], sp[9])
          vim.api.nvim_buf_set_extmark(buf, S.ns_ansi, row0, sc, {
            end_row = row0,
            end_col = ec,
            hl_group = hl,
          })
        end
      end
    end
  end
end


M.normalize_ansi_color = normalize_ansi_color
M.color_cache_token = color_cache_token
M.resolve_ansi16_hex = resolve_ansi16_hex
M.apply_ansi_color = apply_ansi_color
M.apply_ansi_hl = apply_ansi_hl
M.ensure_ansi_hl = ensure_ansi_hl
M.apply_line_ansi_spans = apply_line_ansi_spans
M.sync_transparent_bg = sync_transparent_bg

return M
