# Drive Insert vs Passthrough Mode from Session Lifecycle

A **Session Buffer** switches the meaning of insert-entry actions (`i`/`a`) based on whether it is in **Idle State** or **Running State**. When **Idle**, insert-entry enters **Insert Mode** on the **Active Prompt**; when **Running**, **Normal Mode** stays free to browse and yank the streaming **Output Block** (with `Ctrl+C` signaling the foreground process), while insert-entry enters **Passthrough Mode** to route keystrokes directly to the running process.

## Considered Options

- **Auto-detect only (Alternate Screen / `!ICANON`) + dedicated resume key**: Automatically switch to **Passthrough Mode** only when the child toggles raw TTY flags or Alternate Screen, and require a separate chord to re-enter after escaping. Rejected because canonical line-buffered interactive tools (such as `read`, `python3`, or `sudo`) never enter raw mode or Alternate Screen, leaving users unable to feed stdin, and because remembering a separate resume key adds friction.

## Consequences

- Both canonical stdin programs and resumed full-screen TUIs (after pressing the **Escape Chord**) share one consistent mental model: press `i` to talk to whatever is currently running, press the **Escape Chord** to step back into **Normal Mode**.
- Auto-detection of Alternate Screen and raw mode still triggers **Passthrough Mode** automatically as a convenience so full-screen TUIs work immediately on launch.
