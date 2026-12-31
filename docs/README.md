# Documentation index

> [!WARNING]
> **Work in progress (early alpha).** APIs and behavior may change before 1.0.

## Guides

| Topic | English | 简体中文 |
| :--- | :--- | :--- |
| Home | [README.md](../README.md) | [README.zh-CN.md](../README.zh-CN.md) |
| Getting started | [getting-started.md](getting-started.md) | [getting-started.zh-CN.md](getting-started.zh-CN.md) |
| User guide | [guide.md](guide.md) | [guide.zh-CN.md](guide.zh-CN.md) |
| Configuration and Lua API | [configuration.md](configuration.md) | [configuration.zh-CN.md](configuration.zh-CN.md) |
| Architecture and verification | [architecture.md](architecture.md) | [architecture.zh-CN.md](architecture.zh-CN.md) |

## Glossary and architecture decision records

- [GLOSSARY.md](../GLOSSARY.md) defines domain terms and core contracts.
- [0001-buffer-as-shell-session.md](adr/0001-buffer-as-shell-session.md) explains why splits create independent Session Buffers.
- [0002-immutable-executions.md](adr/0002-immutable-executions.md) explains why historical Executions stay read-only.
- [0003-lifecycle-driven-insert-and-passthrough.md](adr/0003-lifecycle-driven-insert-and-passthrough.md) explains how session lifecycle drives Insert and Passthrough modes.

## Formal specifications

- [BufferBlocks.tla](../specs/BufferBlocks.tla) checks Session Buffer block layout, Active Prompt recovery, and background job output isolation.
- [SessionProtocol.tla](../specs/SessionProtocol.tla) checks multi-session mode, focus, and lifecycle safety and liveness.
- [PtyLeaderProtocol.tla](../specs/PtyLeaderProtocol.tla) checks persistent PTY session leader process-group and file descriptor handoffs.
- [PromptLspProtocol.tla](../specs/PromptLspProtocol.tla) checks Active Prompt LSP request and response handling.

## Assets

- [nvsh-cover.png](assets/nvsh-cover.png) is the README cover banner.
- [nvsh-demo.gif](assets/nvsh-demo.gif) is the interactive demo recording.
- [screenshot-prompt-lsp.png](assets/screenshot-prompt-lsp.png) shows Prompt LSP semantic highlighting and completion.
- [screenshot-buffer-vim.png](assets/screenshot-buffer-vim.png) shows a folded execution and output text object selection.
- [screenshot-telescope.png](assets/screenshot-telescope.png) shows the optional `telescope.nvim` plugin running inside `nvsh`.
- [screenshot-splits.png](assets/screenshot-splits.png) shows independent shell sessions after `:vsplit`.
