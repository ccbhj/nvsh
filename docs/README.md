# Documentation Index

## Glossary

- [GLOSSARY.md](../GLOSSARY.md) — Domain terminology and core contracts.

## Architecture Decision Records (`adr/`)

- [0001-buffer-as-shell-session.md](adr/0001-buffer-as-shell-session.md) — Model Shell Sessions as Pane-Scoped Buffers (Overturns Shared-Buffer Splits)
- [0002-immutable-executions.md](adr/0002-immutable-executions.md) — Keep Historical Executions Immutable in Core
- [0003-lifecycle-driven-insert-and-passthrough.md](adr/0003-lifecycle-driven-insert-and-passthrough.md) — Drive Insert vs Passthrough Mode from Session Lifecycle

## Formal Specifications (`../specs/`)

- [BufferBlocks.tla](../specs/BufferBlocks.tla) — Session Buffer block layout, Active Prompt recovery, and background job output isolation
- [SessionProtocol.tla](../specs/SessionProtocol.tla) — Multi-session mode, focus, and lifecycle coordination
- [PtyLeaderProtocol.tla](../specs/PtyLeaderProtocol.tla) — Persistent PTY session leader process-group and fd handoff protocol
- [PromptLspProtocol.tla](../specs/PromptLspProtocol.tla) — Active Prompt LSP async request/response protocol

## Assets (`assets/`)

- [nvsh-demo.gif](assets/nvsh-demo.gif) — Interactive demo recording

![nvsh demo](assets/nvsh-demo.gif)
