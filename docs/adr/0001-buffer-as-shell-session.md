# Model Shell Sessions as Pane-Scoped Buffers (Overturns Shared-Buffer Splits)

Each persistent interactive shell session is still backed by a Neovim **Session Buffer**, but **Windows** follow a tmux-style pane-as-session lifecycle rather than Vim's shared-buffer split model. A **Session Buffer** can be displayed in at most one non-floating **Window** at a time (mirroring the same **Session Buffer** across two **Windows** simultaneously is disallowed).

- Splitting or opening a new blank tab from a **Session Buffer** without a file target (`:vsplit`, `:split`, `<C-w>v`, `<C-w>s`, `:vnew`, `:new`, `:tab split`, `:tabnew`) automatically creates a fresh independent **Session Buffer** in the new **Window**, inheriting the source **Session Buffer**'s working directory.
- Attempting to open an already-visible **Session Buffer** in a second non-floating **Window** (for example via `:sbuffer <buf>` or `:b <buf>`) opens a fresh independent **Session Buffer** inheriting that session's working directory instead of mirroring.
- Splits with an explicit file argument (`:vsplit foo.rs`, `:vnew foo.rs`, `:tabnew foo.rs`) and splits initiated from a **File Buffer** preserve standard Vim **File Buffer** behavior.
- Closing the last non-floating **Window** displaying a **Session Buffer** (`:q`, `<C-w>c`, `:tabclose`, `:only`) automatically terminates that shell session and deletes its buffer so no zombie sessions linger in `:ls`. Switching buffers in-place within the same **Window** (`:e foo.rs`, `gf`) keeps the **Session Buffer** alive hidden in the background so `:b#` can return to it.

## Considered Options

- **Vim shared-buffer split model (superseded)**: The original ADR-0001 decision mapped multiple **Windows** onto one **Session Buffer** and left sessions alive on `:q`. Overturned because shell users expect splits to launch independent shells inheriting the current directory and expect closing a split to clean up its shell process, while simultaneous multi-window views of one **Session Buffer** complicate prompt focus and viewport management.
- **Pane-as-session with opt-in mirroring (`:NvshMirror`)**: Rejected to preserve a strict single-window invariant for **Session Buffers** and avoid dual-viewport prompt/cursor synchronization edge cases.

## Consequences

- A single `nvsh` host manages multiple independent shell engines keyed by **Session Buffer**, while still sharing **File Buffers**, **Registers**, the **Quickfix List**, and the **History Buffer** across the workspace.
- Host `:cd`/`:lcd` and shell `cd` synchronize against the active **Session Buffer**'s working directory; splits spawned from a **Session Buffer** inherit that `cwd` at creation time and remain isolated thereafter.
- Neovim window lifecycle autocmds (`WinNew`, `BufWinEnter`, `WinClosed`) enforce the no-mirroring invariant, auto-create inherited sessions on no-file splits/tabs, and destroy sessions when their last non-floating **Window** closes, while explicit commands (`:NvshNew`, `:NvshSplit`, `:NvshVsplit`, `:NvshTabnew`) retain their explicit/default `cwd` semantics.
