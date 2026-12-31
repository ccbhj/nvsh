# Architecture and verification

[简体中文](architecture.zh-CN.md) | [Docs index](README.md) | [Home](../README.md)

> [!WARNING]
> **Work in progress (early alpha).** Internal modules continue to change as edge cases are found and fixed.

## Layers

`nvsh` compiles into one Rust binary composed of three layers:

1. **Terminal host and compositor (`src/app.rs`, `src/nvim/grid.rs`, `src/render/`).**
   Handles raw terminal I/O with `crossterm`, consumes Neovim's `ext_linegrid` UI protocol from `nvim --embed`, composites floating windows by `zindex` and `compindex`, and writes minimal screen diffs. It also routes keys between Normal, Insert, Visual, Command-line, and Passthrough modes while watching for `<C-\><C-n>`.
2. **Embedded Neovim Lua bridge (`lua/nvsh/`).**
   Implements the Session Buffer block layout (`blocks.lua`), pane-as-session window rules (`window_policy.lua`), prompt submission and history (`prompt.lua`, `history.lua`), shell text objects and extraction commands (`nav.lua`), the in-process LSP bridge (`lsp.lua`), and the public `_G.nvsh` API (`bridge.lua`). `on_lines` guards and extmark boundaries keep submitted history read-only and restrict undo to the Active Prompt.
3. **Shell engine, PTY leader, and Prompt LSP (`src/session.rs`, `src/shell/`).**
   `SessionManager` runs one persistent `brush-core` POSIX and Bash-compatible shell instance per Session Buffer. A dedicated PTY session leader (`src/shell/pty_leader.rs`) manages process groups, controlling TTY handoffs, file descriptor relocation, signals (`SIGINT` and `SIGTSTP`), and child reaping. `src/shell/ansi.rs` parses ANSI and VT output into styled buffer lines. `src/shell/lsp/` serves diagnostics, completions, hover, formatting, indentation, and semantic tokens. `src/shell/headless.rs` runs `-c`, script files, and piped stdin without starting Neovim.

## Architecture decision records

Core design decisions live in [`docs/adr/`](adr/0001-buffer-as-shell-session.md), and domain terms live in [`GLOSSARY.md`](../GLOSSARY.md):

- [ADR-0001](adr/0001-buffer-as-shell-session.md) keeps each Session Buffer in at most one non-floating Window. No-file splits and tabs spawn new sessions that inherit `cwd`, and closing the last window destroys the session.
- [ADR-0002](adr/0002-immutable-executions.md) freezes submitted Command Headers and Output Blocks. Replay copies text into the Active Prompt, and Visual `!` appends a new Execution.
- [ADR-0003](adr/0003-lifecycle-driven-insert-and-passthrough.md) ties `i` and `a` to session lifecycle so idle editing, canonical stdin tools, and full-screen TUIs share one rule.

## Formal verification and tests

Four TLA+ specifications under [`specs/`](../specs/BufferBlocks.tla) are checked with TLC alongside Rust unit, integration, POSIX conformance, and `proptest` suites:

| Spec | Scope |
| :--- | :--- |
| [BufferBlocks.tla](../specs/BufferBlocks.tla) | Session Buffer block layout, Active Prompt recovery, and background job output isolation |
| [SessionProtocol.tla](../specs/SessionProtocol.tla) | Multi-session mode, focus, and lifecycle safety and liveness |
| [PtyLeaderProtocol.tla](../specs/PtyLeaderProtocol.tla) | Persistent PTY session leader process-group and file descriptor handoffs |
| [PromptLspProtocol.tla](../specs/PromptLspProtocol.tla) | Active Prompt LSP async request lifecycle and stale-response rejection |

Run the verification suite locally:

```sh
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test --test domain_workspace -- --test-threads=1
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test
cargo clippy --all-targets -- -D warnings
./scripts/verify-all.sh
```
