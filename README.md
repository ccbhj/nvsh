<div align="center">

<img src="docs/assets/nvsh-cover.png" alt="nvsh cover banner" width="100%" />

# nvsh

A POSIX and Bash-compatible interactive shell where the entire session is a Neovim buffer.

[![Status: WIP](https://img.shields.io/badge/status-WIP%20%2F%20early%20alpha-orange.svg)](#status)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Neovim >= 0.11](https://img.shields.io/badge/neovim-%3E%3D%200.11-57A143.svg)](https://neovim.io/)
[![Rust](https://img.shields.io/badge/rust-edition%202024-DEA584.svg)](https://www.rust-lang.org/)

English | [简体中文](README.zh-CN.md)

</div>

> [!WARNING]
> **Work in progress (early alpha).** `nvsh` is under active development. Expect rough edges and breaking changes before 1.0. Keep your current shell available as a fallback.

<p align="center">
  <img src="docs/assets/nvsh-demo.gif" alt="nvsh interactive demo" width="100%" />
</p>

## Why nvsh

Most shells use a line editor with a partial `vi-mode` for the current command and rely on the terminal emulator for scrollback. When you need to copy output or search earlier logs, you often switch to the mouse.

`nvsh` embeds Neovim as the interface of a POSIX and Bash-compatible shell. Past commands, command outputs, and the active prompt live in one Neovim buffer.

- **Navigate and copy with Vim motions.** Move with `hjkl`, search with `/`, jump between command blocks with `[[` and `]]`, select output with `vio`, and yank into any register.
- **Keep history read-only.** Submitted commands and output blocks are immutable. Pressing `u` in the active prompt never changes past output.
- **Switch modes by session state.** When idle, `i` and `a` edit the active prompt. While a command runs, Normal mode navigates streaming output, and `i` or `a` sends raw keystrokes to the running process. Full-screen TUIs such as `fzf`, `vim`, and `htop` enter passthrough automatically. Press `<C-\><C-n>` to return to Normal mode.
- **Bring your Neovim plugins.** Use themes, statuslines, pickers, and motions from the Neovim plugin ecosystem inside an isolated `~/.local/share/nvsh` setup (all optional, not built in).
- **Use the built-in Prompt LSP.** Get diagnostics, completions (builtins, aliases, functions, environment variables, and paths under `cwd`), hover (`K`), formatting, indentation on newline, and semantic highlighting inside the active prompt.
- **Split windows into independent sessions.** `:vsplit`, `:split`, `:vnew`, `:new`, and `:tabnew` create new shell sessions that inherit `cwd`. Closing the last window for a session ends that session.
- **Compatible with Bash.** Runs POSIX and Bash syntax, RC files, job control, and scripts directly.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/assets/screenshot-prompt-lsp.png" alt="Prompt LSP syntax highlighting and completion" width="100%" /></td>
    <td width="50%"><img src="docs/assets/screenshot-buffer-vim.png" alt="Unified Neovim buffer with folds and shell text objects" width="100%" /></td>
  </tr>
  <tr>
    <td align="center">Prompt LSP highlight and completion</td>
    <td align="center">Fold (<code>za</code>) and selection (<code>vio</code>)</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/assets/screenshot-telescope.png" alt="Optional telescope.nvim plugin running inside nvsh" width="100%" /></td>
    <td width="50%"><img src="docs/assets/screenshot-splits.png" alt="Pane-as-session vertical split" width="100%" /></td>
  </tr>
  <tr>
    <td align="center">Optional plugins (<code>telescope.nvim</code>, <code>lualine</code>)</td>
    <td align="center"><code>:vsplit</code> independent sessions</td>
  </tr>
</table>

## Requirements

- Neovim 0.11 or newer (0.12 or newer enables semantic token highlighting in the active prompt)
- Rust 1.85 or newer (edition 2024)
- macOS or Linux
- Optional: a [Nerd Font](https://www.nerdfonts.com/) if your prompt or plugins use icons

## Install

Download a prebuilt binary from [GitHub Releases](https://github.com/ccbhj/nvsh/releases) (macOS arm64/x86_64 and Linux x86_64/arm64), then extract and install it:

```sh
tar -xzf nvsh-<version>-<target>.tar.gz
install -m 0755 nvsh-<version>-<target>/nvsh /usr/local/bin/nvsh
```

Or install from GitHub with Cargo:

```sh
cargo install --git https://github.com/ccbhj/nvsh
```

Or build from source:

```sh
git clone https://github.com/ccbhj/nvsh.git
cd nvsh
cargo build --release
install -m 0755 target/release/nvsh /usr/local/bin/nvsh
```

## Quick start

Run `nvsh` in your terminal:

```sh
nvsh
```

`nvsh` loads `~/.config/nvsh/init.lua` via `NVIM_APPNAME=nvsh`, so it does not modify `~/.config/nvim`. Copy the starter config to customize it:

```sh
mkdir -p ~/.config/nvsh
cp examples/init.lua ~/.config/nvsh/init.lua
```

Here is a minimal `~/.config/nvsh/init.lua`:

```lua
_G.nvsh_config = {
  lsp = {
    enabled = true,
    autotrigger = true, -- set false if you use blink.cmp or nvim-cmp
  },
  shell = {
    rc = {
      { path = "~/.bashrc", optional = true },
    },
  },
}

vim.opt.termguicolors = true
vim.opt.ignorecase = true
vim.opt.smartcase = true
```

See the [Getting started guide](docs/getting-started.md) and the [Configuration and Lua API reference](docs/configuration.md) for optional plugin setups.

## Essential keybindings and commands

| Action | Key or command |
| :--- | :--- |
| Edit active prompt (idle) or enter Passthrough (running) | `i`, `a`, `I`, or `A` |
| Exit Passthrough back to Normal mode | `<C-\><C-n>` |
| Suspend or interrupt running command | `<C-z>` or `<C-c>` |
| Copy historical command into active prompt | `e` |
| Replay command under cursor | `<CR>` (Normal mode) |
| Jump between command blocks | `[[` or `]]` |
| Fold or unfold execution output | `za` |
| Shell text objects (output, command, argument, pipeline) | `io`/`ao`, `ic`/`ac`, `ia`/`aa`, `ip`/`ap` |
| Pipe selected output into a new command | Visual `!` or `:NvshPipe <cmd>` |
| Populate quickfix list from output block | `:NvshQuickfix [cmd_id]` |
| Diff two execution outputs side by side | `:NvshDiff [id_a] [id_b]` |
| Open editable cross-session history buffer | `:NvshHistory` or `q$` |
| Clear session buffer | `:NvshClear` or `:clear` |
| Create a new session window, split, or tab | `:NvshNew`, `:NvshSplit`, `:NvshVsplit`, `:NvshTabnew` |
| Detach a background job into its own session | `:NvshDetach` |

## Status

`nvsh` is work in progress (early alpha). Current state:

- Runs on macOS and Linux with unit tests, integration tests, POSIX conformance tests, and `proptest` suites.
- Models four core protocols in TLA+ and checks them with TLC (`BufferBlocks`, `SessionProtocol`, `PtyLeaderProtocol`, and `PromptLspProtocol`).
- Supports interactive editing, Prompt LSP, job control, and headless POSIX and Bash script execution.

Known limits before 1.0:

- The Lua config shape and `_G.nvsh` API may change.
- Windows is not supported yet.
- Edge cases across terminals and third-party Neovim plugins are still being fixed.

Run the local verification suite:

```sh
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test --test domain_workspace -- --test-threads=1
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test
cargo clippy --all-targets -- -D warnings
./scripts/verify-all.sh
```

## License

[MIT](LICENSE)
