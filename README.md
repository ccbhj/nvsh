# nvsh

A POSIX/Bash-compatible interactive shell where the entire session is a real Neovim buffer.

![nvsh demo](docs/assets/nvsh-demo.gif)

Instead of bolting a `vi-mode` line editor onto a traditional terminal, `nvsh` embeds Neovim (`ext_linegrid` + Lua bridge) directly over a persistent `brush-core` shell engine and a dedicated PTY session leader. History, output, and the active prompt live in one Neovim buffer—so motions, text objects, search, registers, folds, visual selections, and your Neovim plugins work seamlessly across everything.

## Features

- **Real Neovim buffer across history & output** — Move, search, yank, and fold past commands and outputs with native Vim motions instead of reaching for the mouse.
- **Immutable executions & prompt-scoped undo** — Submitted command headers and output blocks are strictly read-only; `u` in the active prompt never corrupts past output.
- **Lifecycle-driven Insert vs on-demand Passthrough** — When idle, `i`/`a` edits the prompt. While a command is running, Normal mode stays free to browse/yank streaming output, and `i`/`a` enters raw PTY Passthrough (auto-entered for `fzf`, `vim`, `htop`, etc.; exit with `<C-\><C-n>`).
- **Native Neovim plugin ecosystem** — Load lightweight plugins isolated under `~/.local/share/nvsh` (e.g. `tokyonight.nvim`, `flash.nvim`, `lualine.nvim`, `nvim-surround`).
- **Built-in Prompt LSP** — In-process diagnostics, completions (builtins, aliases, functions, env vars, cwd paths), hover, auto-formatting, on-type indentation, and semantic tokens highlighting.
- **Pane-as-session splits & tabs** — `:vsplit`, `:split`, `:vnew`, `:new`, `:tabnew` spawn independent shell sessions inheriting `cwd`, and closing the last window cleans up the session.
- **Job control & RC loading** — `Ctrl-Z`, `fg`, `bg`, `jobs`, `disown`, `wait`, `kill %1`, bare `%`/`%1`/`%?substr` shortcuts, and configurable RC sourcing.
- **Headless POSIX/Bash execution** — Works as a script runner and `$SHELL` target (`-c`, script files, piped stdin) with exact exit codes.

## Requirements

- **Neovim** >= 0.11 (0.12+ recommended for semantic tokens highlighting)
- **Rust toolchain** (supports Rust edition 2024)
- **OS**: macOS or Linux

## Install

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

## Configuration

`nvsh` loads `~/.config/nvsh/init.lua` automatically via `NVIM_APPNAME=nvsh`, keeping your main Neovim config isolated. See [`examples/init.lua`](examples/init.lua) for a ready-to-copy starter config covering:

- Prompt LSP toggles (`lsp.enabled`, `lsp.autotrigger`)
- Shell RC loading (`shell.rc = false | true | "~/.nvshrc" | { ... }`)
- Execution decoration hooks (`decorate_execution`)
- Optional plugins via `lazy.nvim` under `~/.local/share/nvsh`

## Keybindings & Ex Commands

| Action | Key / Command |
| :--- | :--- |
| Edit active prompt (Idle) / enter Passthrough (Running) | `i` / `a` / `I` / `A` |
| Exit Passthrough back to Normal mode | `<C-\><C-n>` |
| Suspend / interrupt running command | `<C-z>` / `<C-c>` |
| Copy historical command into active prompt | `e` |
| Replay command under cursor | `<CR>` (Normal mode) |
| Jump between command headers | `[[` / `]]` |
| Shell text objects (output, command, arg, pipeline) | `io`/`ao`, `ic`/`ac`, `ia`/`aa`, `ip`/`ap` |
| Open editable history buffer | `:NvshHistory` |
| Pipe selected output into a new command | `:NvshPipe <cmd>` (or Visual `!`) |
| Populate quickfix from output block | `:NvshQuickfix [cmd_id]` |
| Diff two execution outputs | `:NvshDiff [id_a] [id_b]` |
| Clear session buffer | `:NvshClear` (or `:clear`) |
| New session window / split / tab | `:NvshNew` / `:NvshSplit` / `:NvshVsplit` / `:NvshTabnew` |

## Documentation & Verification

- [docs/README.md](docs/README.md) — Documentation index
- [GLOSSARY.md](GLOSSARY.md) — Domain terminology and contracts
- [docs/adr/](docs/adr/0001-buffer-as-shell-session.md) — Architecture Decision Records
- [specs/](specs/BufferBlocks.tla) — TLA+ formal specifications (`BufferBlocks`, `SessionProtocol`, `PtyLeaderProtocol`, `PromptLspProtocol`)

Run the full verification suite (unit, integration, POSIX conformance, property tests, and TLA+/TLC model checking):

```sh
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test --test domain_workspace -- --test-threads=1
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test
cargo clippy --all-targets -- -D warnings
./scripts/verify-all.sh
```

## License

[MIT](LICENSE)
