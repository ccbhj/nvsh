# nvsh

The domain language for a Vim-native interactive terminal shell that maps Vim's editing and workspace concepts directly onto shell sessions, command execution, and terminal interaction.

## Workspace Hierarchy

**Session Buffer**:
A persistent interactive shell session—with its own working directory (kept in sync with host directory changes while active), environment, command history, **Executions**, and **Active Prompt**—represented as a single buffer displayed in at most one non-floating **Window** at a time. Splitting or opening a blank **Tab** from a **Session Buffer** creates a fresh independent **Session Buffer** inheriting its working directory. Terminated via shell exit, explicit buffer destruction, or closing the last non-floating **Window** displaying it; switching buffers in-place within the same **Window** (`:e`, `gf`) keeps it alive hidden in the background.
_Avoid_: Shell pane, terminal instance, console

**File Buffer**:
A standard editable file buffer coexisting alongside **Session Buffers** in the same workspace.
_Avoid_: Document, editor tab

**History Buffer**:
A persistent, searchable, editable buffer exposing cross-session command history (mirroring Vim's command-line window), where past commands can be curated or dispatched into the active **Session Buffer**.
_Avoid_: History popup, history list

**Window**:
A viewport displaying a **Session Buffer** or **File Buffer**. Multiple **Windows** may view the same **File Buffer** simultaneously, but a **Session Buffer** is never mirrored across two non-floating **Windows** at the same time; splitting from a **Session Buffer** without a file target spawns a fresh independent **Session Buffer** inheriting its working directory, and closing the last non-floating **Window** showing a **Session Buffer** terminates that session.
_Avoid_: Pane, split session

**Tab**:
A named or numbered layout of **Windows** over the shared workspace; switching **Tabs** keeps **Session Buffers** in other **Tabs** alive, opening a blank **Tab** or `:tab split` from a **Session Buffer** spawns a fresh independent **Session Buffer** inheriting its working directory, and closing a **Tab** terminates the **Session Buffers** shown in its **Windows** without affecting **File Buffers** or hidden **Session Buffers**.
_Avoid_: Browser tab, shell tab

## Modes

**Normal Mode**:
The modal navigation and operator state over a buffer, allowing motion, search, selection, yanking, and text objects across both the **Active Prompt** and read-only **Executions**.
_Avoid_: Command mode

**Insert Mode**:
The modal text-editing state that writes characters into the **Active Prompt** (or a **File Buffer**), never forwarding keystrokes to a running foreground process.
_Avoid_: Input mode, typing mode

**Visual Mode**:
The characterwise, linewise, or blockwise selection state over any region of a **Session Buffer** or **File Buffer**, enabling structured extraction from **Output Blocks** into registers.
_Avoid_: Select mode, copy mode

**Passthrough Mode**:
The raw terminal state in which keystrokes (including Escape and Ctrl-C) route directly to a foreground interactive process until the **Escape Chord** returns control to **Normal Mode**.
_Avoid_: Terminal mode, raw input mode

**Command-line Mode**:
The meta-command and search prompt directed at the shell host itself (such as layout, buffer lifecycle, saving, or search), distinct from both shell command entry and foreground process input.
_Avoid_: Ex shell, prompt mode

**Escape Chord**:
The reserved key sequence that exits **Passthrough Mode** back into **Normal Mode** without terminating the running foreground process.
_Avoid_: Prefix key, abort key

## Session Buffer Structure

**Execution**:
An immutable historical record of one submitted shell command inside a **Session Buffer**, pairing a frozen **Command Header**, its **Output Block**, exit status, and working directory snapshot.
_Avoid_: Cell, turn, entry, command block

**Command Header**:
The frozen, read-only command text at the top of an **Execution**; replaying or revising it copies its text into the **Active Prompt** or appends a new **Execution** rather than mutating history.
_Avoid_: Editable history line, past prompt

**Output Block**:
The read-only styled output body belonging to an **Execution**, addressable as a unit by text objects and freely navigable in **Normal Mode** and **Visual Mode**.
_Avoid_: Scrollback, log area

**Active Prompt**:
The single mutable input zone at the bottom of a **Session Buffer** where the next shell command is composed and submitted; its `$ ` indicator is non-textual inline presentation so editing starts at column 0, and undo and redo history are strictly scoped to this zone and never alter past **Executions**.
_Avoid_: Input line, command box

**Prompt LSP**:
An in-process Neovim Language Server Protocol client attached per **Session Buffer** that projects only the **Active Prompt**—never historical **Executions**—to provide completion, diagnostics, and hover exclusively during **Idle State**, clearing diagnostics immediately upon entering **Running State**.
_Avoid_: Shell autocomplete plugin, terminal intellisense

**Execution Fold**:
A foldable region spanning a single **Execution**, governed by native Vim fold configuration so long **Output Blocks** collapse to their **Command Header** and summary without mutating buffer text.
_Avoid_: Output collapse widget, log drawer

**Execution Metadata**:
Structured, non-textual attributes attached to an **Execution** (such as status, exit code, duration, and working directory) exposed through configuration and plugin hooks so decorations never pollute copied buffer text.
_Avoid_: Right prompt text, inline badge text

## Session Lifecycle

**Idle State**:
The state of a **Session Buffer** with no foreground process running, where an **Active Prompt** is open and insert-entry actions enter **Insert Mode**.
_Avoid_: Ready mode, waiting mode

**Running State**:
The state of a **Session Buffer** while a foreground process is executing an **Execution**; **Normal Mode** freely navigates the streaming **Output Block**, while insert-entry actions enter **Passthrough Mode** to feed the process's stdin or resume an escaped terminal view.
_Avoid_: Busy mode, blocked mode

**Background Job**:
An asynchronous or suspended process within a **Session Buffer** (started via `&` or standard suspend/resume) whose output remains isolated to its own **Execution**'s **Output Block** without disrupting the **Active Prompt**, and which may be detached into an independent **Session Buffer**.
_Avoid_: Detached daemon, hidden task

## Navigation & Extraction

**Register**:
A named, unnamed, or system clipboard slot shared across all **Session Buffers** and **File Buffers**, carrying extracted text between **Output Blocks** and the **Active Prompt**.
_Avoid_: Cut buffer, yank ring

**Quickfix List**:
A structured list of file-and-line diagnostics populated from an **Output Block**, linking shell output directly to locations in **File Buffers**.
_Avoid_: Error list, output index

**Viewport Clear**:
A shell-level screen clear that scrolls previous **Executions** above the visible **Window** while keeping the full history intact in the **Session Buffer**.
_Avoid_: Buffer wipe, history reset

**History Purge**:
A host-level command that discards all past **Executions** from a **Session Buffer**, resetting it to a single empty **Active Prompt**.
_Avoid_: Clear screen

**Shell Text Object**:
A structure- or syntax-aware target unit—including **Output Block**, **Command Header**, shell argument, and pipeline segment—composable with Vim operators and **Visual Mode**.
_Avoid_: Custom selection shortcut

**Pipe Filter**:
Applying Vim's filter operator to a selection inside a read-only **Output Block**, feeding that selection as stdin into a new **Execution** at the bottom of the **Session Buffer** rather than mutating history.
_Avoid_: In-place output filter, scratch transform

**Execution Diff**:
A side-by-side read-only diff view comparing the **Output Blocks** of any two **Executions** without altering their source **Session Buffers**.
_Avoid_: Output compare modal

**Macro**:
A recorded sequence of Vim keystrokes strictly scoped to synchronous buffer editing, never waiting across asynchronous **Running State** commands.
_Avoid_: Shell script macro, replay script

## Extensibility & Scope

**Session Event**:
A lifecycle event emitted by a **Session Buffer** (such as command submission, command completion, working-directory change, **Passthrough Mode** transition, or **Background Job** creation) that plugins and user configuration can subscribe to.
_Avoid_: Callback, shell hook

**Session Scope**:
State private to a single **Session Buffer**—its working directory, environment variables, shell options, and local **Executions**.
_Avoid_: Tab env, local state

**Workspace Scope**:
State shared across all **Session Buffers** and **File Buffers**—**Registers**, the **Quickfix List**, the **History Buffer**, and global host configuration.
_Avoid_: Global shell state
