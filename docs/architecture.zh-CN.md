# 架构与验证

[English](architecture.md) | [文档索引](README.md) | [首页](../README.zh-CN.md)

> [!WARNING]
> **项目开发中（early alpha）。** 随着边界问题被发现和修复，内部模块仍会继续调整。

## 模块分层

`nvsh` 编译为单个 Rust 二进制，由三层组成：

1. **终端宿主与合成器（`src/app.rs`、`src/nvim/grid.rs`、`src/render/`）。**
   通过 `crossterm` 管理原始终端 I/O，接入 `nvim --embed` 的 `ext_linegrid` UI 协议，按 `zindex` 和 `compindex` 合成浮窗，并输出最小化 diff。它还负责在 Normal、Insert、Visual、Command-line 和 Passthrough 模式间路由按键，并监听 `<C-\><C-n>`。
2. **嵌入式 Neovim Lua 桥接层（`lua/nvsh/`）。**
   实现 Session Buffer 块结构（`blocks.lua`）、pane-as-session 窗口规则（`window_policy.lua`）、命令提交与历史（`prompt.lua`、`history.lua`）、Shell 文本对象与提取命令（`nav.lua`）、进程内 LSP 桥接（`lsp.lua`）和公开 `_G.nvsh` API（`bridge.lua`）。`on_lines` 守卫和 extmark 边界保证历史区域只读，并把撤销限制在 Active Prompt 内。
3. **Shell 引擎、PTY Leader 与 Prompt LSP（`src/session.rs`、`src/shell/`）。**
   `SessionManager` 为每个 Session Buffer 运行一个独立的持久化 `brush-core`（POSIX 和 Bash 兼容）Shell 实例。常驻 PTY session leader（`src/shell/pty_leader.rs`）负责进程组、控制终端交接、文件描述符重定位、信号（`SIGINT`、`SIGTSTP`）以及子进程回收。`src/shell/ansi.rs` 解析 ANSI 和 VT 输出并写入带样式的 Buffer 行。`src/shell/lsp/` 提供诊断、补全、悬浮文档、格式化、缩进和语义高亮。`src/shell/headless.rs` 在不启动 Neovim 的情况下执行 `-c`、脚本文件和管道 stdin。

## 架构决策记录（ADR）

核心决策记录在 [`docs/adr/`](adr/0001-buffer-as-shell-session.md)，领域术语定义在 [`GLOSSARY.md`](../GLOSSARY.md)：

- [ADR-0001](adr/0001-buffer-as-shell-session.md)：每个 Session Buffer 同一时刻最多显示在一个非浮窗 Window 中；无文件分屏会新建继承 `cwd` 的会话，关闭最后一个窗口时销毁对应会话。
- [ADR-0002](adr/0002-immutable-executions.md)：冻结已提交的命令头和输出块；重放会把文本复制到 Active Prompt，Visual `!` 会追加新的 Execution。
- [ADR-0003](adr/0003-lifecycle-driven-insert-and-passthrough.md)：让 `i` 和 `a` 的语义随会话状态切换，统一空闲编辑、行缓冲 stdin 工具和全屏 TUI 的操作方式。

## 形式化验证与测试

除了 Rust 单元测试、集成测试、POSIX 一致性测试和 `proptest` 属性测试外，[`specs/`](../specs/BufferBlocks.tla) 下还用 TLA+ 建模并用 TLC 验证了四份协议：

| 规约 | 覆盖范围 |
| :--- | :--- |
| [BufferBlocks.tla](../specs/BufferBlocks.tla) | Session Buffer 块布局、Active Prompt 恢复和后台任务输出隔离 |
| [SessionProtocol.tla](../specs/SessionProtocol.tla) | 多会话模式、焦点和生命周期的安全性与活性 |
| [PtyLeaderProtocol.tla](../specs/PtyLeaderProtocol.tla) | 常驻 PTY session leader 进程组和文件描述符交接协议 |
| [PromptLspProtocol.tla](../specs/PromptLspProtocol.tla) | Active Prompt LSP 异步请求生命周期与过期响应丢弃 |

本地运行完整校验套件：

```sh
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test --test domain_workspace -- --test-threads=1
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test
cargo clippy --all-targets -- -D warnings
./scripts/verify-all.sh
```
