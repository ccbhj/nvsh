# Configuration and Lua API

[简体中文](configuration.zh-CN.md) | [Docs index](README.md) | [Home](../README.md)

> [!WARNING]
> **Work in progress (early alpha).** The `_G.nvsh_config` options and `_G.nvsh` API may change before 1.0.

## Config isolation

By default, `nvsh` launches Neovim with `NVIM_APPNAME=nvsh`. This keeps shell configuration separate from your IDE setup:

- Init script: `~/.config/nvsh/init.lua`
- History file: `~/.local/share/nvsh/history.jsonl`
- Plugin directory (when using `lazy.nvim`): `~/.local/share/nvsh/lazy/`

Pass `--use-user-nvim` to inherit `~/.config/nvim`, or pass `--init <PATH>` to load another script.

## `_G.nvsh_config` reference

Set `_G.nvsh_config` at the top level of `~/.config/nvsh/init.lua`. `nvsh` reads it before starting the first session, so no autocmd wrapper is needed.

```lua
_G.nvsh_config = {
  statusline = true, -- set false when using lualine.nvim or a custom statusline
  lsp = {
    enabled = true,
    autotrigger = true, -- set false if you use blink.cmp or nvim-cmp
  },
  shell = {
    -- Auto-load shell RC files for each new session (default: false):
    --   false                                                    -- disabled
    --   true                                                     -- source ~/.bashrc if present
    --   "~/.nvshrc"                                              -- source one required file
    --   { "~/.bashrc", { path = "~/.nvshrc", optional = true } } -- source list in order
    rc = false,
  },
  -- Optional non-textual Execution decoration hook (does not modify buffer text):
  decorate_execution = function(buf, meta)
    -- meta holds status, exit_code, duration_ms, cwd, and related fields.
  end,
}
```

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `statusline` | `boolean` | `true` | Enables the built-in statusline. Set `false` when using `lualine.nvim`. |
| `lsp.enabled` | `boolean` | `true` | Attaches the built-in Prompt LSP to each Session Buffer. |
| `lsp.autotrigger` | `boolean` | `true` | Opens the Prompt LSP completion popup automatically while typing. |
| `shell.rc` | `boolean \| string \| table` | `false` | RC files sourced in order when a Session Buffer starts. |
| `decorate_execution` | `function(buf, meta)` | `nil` | Adds extmarks or signs without modifying buffer text. |

## Optional Neovim plugins

None of the plugins below are built in to `nvsh`. Load only the plugins you need so startup stays fast:

- **`folke/tokyonight.nvim`** provides a dark colorscheme and matching highlight groups for floats (`NormalFloat`, `FloatBorder`, and `Telescope*`).
- **`nvim-lualine/lualine.nvim`** can render one statusline per split pane. Set `_G.nvsh_config.statusline = false` and `globalstatus = false`, then read `cwd`, `#seq`, and `exit:<code>` from `_G.nvsh.get_session(0)`.
- **`folke/flash.nvim`** adds label jumps across command output in Normal and Visual modes.
- **`nvim-telescope/telescope.nvim`** provides floating pickers wired to `_G.nvsh`:
  - `<C-r>` in Insert mode opens a deduplicated history picker that calls `_G.nvsh.set_prompt`.
  - `<C-t>` in Insert mode opens a file picker rooted at `sess.cwd` that calls `_G.nvsh.insert_prompt`.
  - `<M-c>` in Insert or Normal mode opens a directory picker that calls `_G.nvsh.submit("cd ...")`.

<p align="center">
  <img src="assets/screenshot-telescope.png" alt="Optional telescope.nvim plugin running inside nvsh" width="90%" />
</p>

## Public Lua API (`_G.nvsh`)

| Function | Description |
| :--- | :--- |
| `_G.nvsh.setup(opts)` | Apply or update `nvsh` configuration. |
| `_G.nvsh.get_session(buf)` | Return session snapshot (`seq`, `cwd`, `lifecycle`, `last_exit_code`, and related fields) for `buf` (`0` means current). |
| `_G.nvsh.get_execution(buf, row0)` | Return Execution metadata covering 0-indexed line `row0`. |
| `_G.nvsh.get_executions(buf)` | Return the ordered list of Execution metadata in `buf`. |
| `_G.nvsh.get_history()` | Return the cross-session command history array. |
| `_G.nvsh.set_prompt(text, opts)` | Replace the Active Prompt text (`opts` accepts `buf` and `enter_insert`). |
| `_G.nvsh.insert_prompt(text, opts)` | Insert text at the cursor or at `{ row, col }` in the Active Prompt. |
| `_G.nvsh.submit(command, opts)` | Submit `command` as a new Execution (`opts` accepts `buf` and `stdin`). |

## Lifecycle events (`User` autocmds)

Subscribe to `nvsh` lifecycle events with `vim.api.nvim_create_autocmd("User", { pattern = ... })`:

- `NvshSessionCreated` fires after a new Session Buffer is initialized (`buf`, `cwd`).
- `NvshCommandSubmitted` fires when the Active Prompt submits a command.
- `NvshCommandFinished` fires when a command completes (`buf`, exit status, and metadata).
- `NvshCwdChanged` fires when a session working directory changes (`buf`, `cwd`).
- `NvshJobBackgrounded` fires when a command moves to the background (`buf`, `cmd_id`).
- `NvshPassthroughEnter` fires when a session enters Passthrough mode (`buf`).
- `NvshPassthroughLeave` fires when a session returns to Normal mode from Passthrough (`buf`).

See [`examples/init.lua`](../examples/init.lua) for a starter config.
