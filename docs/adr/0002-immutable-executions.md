# Keep Historical Executions Immutable in Core

Once a command is submitted, its **Execution** (**Command Header** and **Output Block**) becomes a read-only historical record. Replaying or revising a past command copies it into the **Active Prompt** or appends a fresh **Execution** at the bottom of the **Session Buffer**, preserving an accurate chronological transcript.

## Considered Options

- **Mutable Notebook Cells**: Allowing users to edit a past **Command Header** in place and re-run it. Rejected for core because mutating the command line breaks correspondence with its paired **Output Block** unless outputs are also rewritten in place, which diverges from Vim's linear log/buffer mental model. Notebook-style cell workflows can be layered on later via plugins.

## Consequences

- Current prototype code that allows in-place editing of historical command blocks must be tightened so both **Command Header** and **Output Block** stay read-only, with replay copying to the **Active Prompt** or appending a new **Execution**.
- Applying Vim's filter operator (`!`) to a selection inside a read-only **Output Block** (**Pipe Filter**) feeds that selection as stdin into a new **Execution** at the bottom of the **Session Buffer** rather than mutating the block or opening a disconnected scratch buffer.
