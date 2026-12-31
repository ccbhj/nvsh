# User guide

[简体中文](guide.zh-CN.md) | [Docs index](README.md) | [Home](../README.md)

> [!WARNING]
> **Work in progress (early alpha).** Core workflows work today, but edge cases and ergonomics may change before 1.0.

## Buffer as session

Each interactive shell session in `nvsh` is one Neovim Session Buffer (`nvsh://session/<id>`). It contains two types of regions:

1. **Immutable Executions.** Each submitted command becomes a read-only Command Header paired with its read-only Output Block, exit status, duration, and working directory snapshot.
2. **Active Prompt.** The single editable region at the bottom of the buffer. The prompt glyph is rendered as non-textual presentation (`extmark`), so editing starts at column 0 and yanking does not copy prompt glyphs.

Because history and output are real buffer lines, standard Vim editing works across them:

- Motions and search (`hjkl`, `w`, `b`, `f`, `t`, `/`, `*`, `%`)
- Visual selections (`v`, `V`, `<C-v>`) and registers (`"ay`, `"+y`)
- Optional third-party Neovim plugins such as `flash.nvim` (not built in)
- Undo and redo (`u`, `<C-r>`) scoped strictly to the Active Prompt

<p align="center">
  <img src="assets/screenshot-buffer-vim.png" alt="Unified Neovim buffer with folds and shell text objects" width="90%" />
</p>

## Modes by session lifecycle

Insert-entry keys (`i`, `a`, `I`, `A`) change meaning based on whether the session is idle or running a command. See [ADR-0003](adr/0003-lifecycle-driven-insert-and-passthrough.md) for the design rationale.

| Session state | Normal mode | `i`, `a`, `I`, `A` | `<C-c>` |
| :--- | :--- | :--- | :--- |
| Idle (no foreground job) | Navigate, search, yank, and fold history and output | Enter Insert mode on the Active Prompt | Interrupt or cancel |
| Running (foreground job active) | Browse and yank streaming output | Enter Passthrough mode (send raw keystrokes to the process) | Send `SIGINT` to the foreground process |

- Full-screen TUIs such as `fzf`, `vim`, `htop`, and `less` enter Passthrough mode automatically when they switch to Alternate Screen or raw TTY mode.
- Press `<C-\><C-n>` to exit Passthrough mode back to Normal mode without stopping the process.
- Line-buffered interactive tools such as `read`, `python3`, and `sudo` follow the same rule. Press `i` to write to stdin, and press `<C-\><C-n>` to return to Normal mode.

## Navigation, replay, and folds

| Action | Key or command |
| :--- | :--- |
| Jump to previous or next Command Header | `[[` or `]]` |
| Fold or unfold the current Execution output | `za` |
| Copy historical command into Active Prompt and enter Insert mode | `e` |
| Replay historical command under cursor | `<CR>` (Normal mode) |
| Step backward or forward in history at prompt edge | `<C-p>` or `<C-n>` (`<Up>` or `<Down>`) |
| Open editable cross-session History Buffer | `q$` or `:NvshHistory` |
| Insert newline in multi-line Active Prompt | `<S-CR>` or `<M-CR>` |
| Submit Active Prompt | `<CR>` (Insert mode) |

Long outputs fold to their Command Header and summary (`[N lines · Xms · exit:0]`, `RUNNING`, or `BG`) without modifying buffer text.

## Shell text objects

Combine these text objects with Vim operators (`y`, `v`, `c`, and `d` in mutable zones):

| Text object | Selects |
| :--- | :--- |
| `io` / `ao` | Inner / around Output Block |
| `ic` / `ac` | Inner / around Command Header |
| `ia` / `aa` | Inner / around shell argument |
| `ip` / `ap` | Inner / around pipeline segment |

Common examples:

- `yio` yanks the output of the execution under the cursor.
- `vio` visually selects the output block.
- `yic` yanks the command text under the cursor.
- `cia` changes the shell argument under the cursor in the Active Prompt.

## Output workflows

- **Pipe filter (Visual `!` or `:NvshPipe <cmd>`).** Select lines in a read-only Output Block and type `!grep ERROR<CR>`. `nvsh` keeps history intact and sends the selection as stdin into a new Execution at the bottom of the buffer.
- **Quickfix list (`:NvshQuickfix [cmd_id]`).** Parse file and line diagnostics from an Output Block into Neovim's quickfix list.
- **Execution diff (`:NvshDiff [id_a] [id_b]`).** Compare two Output Blocks side by side in read-only windows.
- **Viewport clear (`<C-l>`, `:clear`, or `:NvshClear`).** Clear the visible viewport or reset the session buffer and focus the Active Prompt.
- **History buffer (`:NvshHistory` or `q$`).** Open a searchable, editable cross-session history buffer similar to Vim's `q:` window.

## Built-in Prompt LSP

Each Session Buffer attaches a built-in Prompt LSP client that sees only the Active Prompt, never past executions. Diagnostics clear automatically when a command starts running.

<p align="center">
  <img src="assets/screenshot-prompt-lsp.png" alt="Prompt LSP syntax highlighting and completion" width="90%" />
</p>

Supported features:

- Completions (`<Tab>`, `<C-x><C-o>`, or autotrigger) for builtins, aliases, functions, environment variables, flags, and paths relative to `cwd`
- Live shell syntax diagnostics scoped to the Active Prompt
- Hover (`K`) in Normal mode inside the Active Prompt
- Formatting (`gq` or `vim.lsp.buf.format`) and indentation on newline or closing keyword
- Semantic token highlighting on Neovim 0.12 or newer

## Pane-as-session splits and tabs

Each Session Buffer is displayed in at most one non-floating Window at a time. See [ADR-0001](adr/0001-buffer-as-shell-session.md) for the design rationale.

<p align="center">
  <img src="assets/screenshot-splits.png" alt="Pane-as-session vertical split" width="90%" />
</p>

- Running `:vsplit`, `:split`, `<C-w>v`, `<C-w>s`, `:vnew`, `:new`, `:tab split`, or `:tabnew` without a file target creates a new independent Session Buffer that inherits `cwd`.
- Splits with a file argument (for example `:vsplit src/main.rs`) and splits from a File Buffer keep standard Vim behavior.
- Closing the last non-floating Window showing a Session Buffer (`:q`, `<C-w>c`, `:tabclose`, or `:only`) ends that session and removes its buffer.
- Switching buffers in place (`:e README.md` or `gf`) keeps the Session Buffer alive in the background so `:b#` returns to it.
- Use `:NvshNew`, `:NvshSplit`, `:NvshVsplit`, or `:NvshTabnew` to open sessions explicitly.

## Job control

Each Session Buffer supports interactive job control:

- `<C-z>` suspends the running foreground job.
- `jobs` lists running and suspended jobs.
- `fg` and `bg` resume a job in the foreground or background.
- `%`, `%1`, and `%?substr` refer to jobs directly.
- `disown`, `wait`, and `kill %1` manage job lifecycle.
- `:NvshDetach` moves a background job into its own Session Buffer.

Background job output stays isolated inside its own Execution Output Block and does not overwrite the Active Prompt.
