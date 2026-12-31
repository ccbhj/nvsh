# 使用指南

[English](guide.md) | [文档索引](README.md) | [首页](../README.zh-CN.md)

> [!WARNING]
> **项目开发中（early alpha）。** 核心工作流已可用，但部分边角体验在 1.0 之前仍会调整。

## Buffer 即会话

在 `nvsh` 中，每个交互式 Shell 会话都是一个 Neovim Session Buffer（`nvsh://session/<id>`），包含两类区域：

1. **不可变 Execution。** 每条提交的命令都会冻结为只读的命令头和配对输出块，并记录退出码、耗时和工作目录快照。
2. **Active Prompt（当前输入区）。** Buffer 底部唯一可编辑的区域。提示符通过非文本 `extmark` 渲染，编辑从第 0 列开始，复制时不会带上提示符字符。

因为历史和输出都是真实的 Buffer 行，Vim 的原生编辑能力可以直接使用：

- 移动和搜索（`hjkl`、`w`、`b`、`f`、`t`、`/`、`*`、`%`）
- 可视选择（`v`、`V`、`<C-v>`）和寄存器（`"ay`、`"+y`）
- 可选第三方 Neovim 插件，例如 `flash.nvim`（不是内置功能）
- 撤销和重做（`u`、`<C-r>`）严格限定在 Active Prompt 内

<p align="center">
  <img src="assets/screenshot-buffer-vim.png" alt="统一 Neovim Buffer 折叠与 Shell 文本对象" width="90%" />
</p>

## 按会话状态切换模式

`i`、`a`、`I`、`A` 的含义由当前会话是否正在运行命令决定。设计背景见 [ADR-0003](adr/0003-lifecycle-driven-insert-and-passthrough.md)。

| 会话状态 | Normal 模式 | `i`、`a`、`I`、`A` | `<C-c>` |
| :--- | :--- | :--- | :--- |
| 空闲（无前台任务） | 浏览、搜索、复制和折叠历史与输出 | 在 Active Prompt 进入 Insert 模式 | 中断或取消 |
| 运行中（有前台任务） | 浏览和复制流式输出 | 进入 Passthrough 透传模式（按键直发进程） | 向当前前台进程发送 `SIGINT` |

- `fzf`、`vim`、`htop`、`less` 等全屏 TUI 切换到 Alternate Screen 或 raw TTY 时，会自动进入透传模式。
- 按 `<C-\><C-n>` 退出透传模式并返回 Normal 模式，不会终止正在运行的进程。
- `read`、`python3`、`sudo` 等行缓冲交互程序遵循同一规则：按 `i` 输入 stdin，按 `<C-\><C-n>` 返回 Normal 模式。

## 导航、重放与折叠

| 操作 | 按键或命令 |
| :--- | :--- |
| 跳转到上一个或下一个命令头 | `[[` 或 `]]` |
| 折叠或展开当前执行输出 | `za` |
| 复制历史命令到 Active Prompt 并进入 Insert 模式 | `e` |
| 重放光标所在历史命令 | `<CR>`（Normal 模式） |
| 在输入区边缘翻阅历史命令 | `<C-p>` 或 `<C-n>`（`<Up>` 或 `<Down>`） |
| 打开可编辑的跨会话历史 Buffer | `q$` 或 `:NvshHistory` |
| 多行 Active Prompt 换行 | `<S-CR>` 或 `<M-CR>` |
| 提交 Active Prompt | `<CR>`（Insert 模式） |

长输出可折叠为命令头加摘要（`[N lines · Xms · exit:0]`、`RUNNING` 或 `BG`），不修改 Buffer 文本。

## Shell 文本对象

可与 `y`、`v`、`c` 以及可编辑区的 `d` 等 Vim 操作符组合：

| 文本对象 | 选中范围 |
| :--- | :--- |
| `io` / `ao` | 输出块内 / 含边界 |
| `ic` / `ac` | 命令头内 / 含边界 |
| `ia` / `aa` | Shell 参数内 / 含边界 |
| `ip` / `ap` | 管道段内 / 含边界 |

常用例子：

- `yio` 复制光标所在执行块的全部输出。
- `vio` 可视选中当前输出块。
- `yic` 复制光标所在命令文本。
- `cia` 修改 Active Prompt 中光标下的参数。

## 输出工作流

- **管道过滤（Visual `!` 或 `:NvshPipe <cmd>`）。** 在只读输出块中选中若干行，输入 `!grep ERROR<CR>`。历史不会被修改，选中行会作为 stdin 送入底部新建的 Execution。
- **Quickfix 列表（`:NvshQuickfix [cmd_id]`）。** 从输出块解析文件路径和行号，导入 Neovim 全局 Quickfix 列表。
- **输出对比（`:NvshDiff [id_a] [id_b]`）。** 并排只读对比两次 Execution 的输出块。
- **清屏（`<C-l>`、`:clear` 或 `:NvshClear`）。** 将历史滚出视口或清空当前会话 Buffer，并把光标放回 Active Prompt。
- **历史 Buffer（`:NvshHistory` 或 `q$`）。** 打开可搜索、可编辑的跨会话历史 Buffer（类似 Vim 的 `q:` 窗口）。

## 内置 Prompt LSP

每个 Session Buffer 挂载一个内置 Prompt LSP 客户端，仅处理 Active Prompt，不包含历史执行块。命令开始运行时诊断会自动清除。

<p align="center">
  <img src="assets/screenshot-prompt-lsp.png" alt="Prompt LSP 语义高亮与补全" width="90%" />
</p>

支持的功能：

- 补全（`<Tab>`、`<C-x><C-o>` 或自动触发）：builtin、alias、函数、环境变量、参数 flag 以及相对 `cwd` 的路径
- 针对 Active Prompt 的实时 Shell 语法诊断
- 在 Active Prompt 的 Normal 模式下按 `K` 查看悬浮文档
- 格式化（`gq` 或 `vim.lsp.buf.format`）以及换行或闭合关键字自动缩进
- 在 Neovim 0.12 及以上版本提供语义 Token 高亮

## Pane-as-Session 分屏与标签页

每个 Session Buffer 同一时刻最多显示在一个非浮窗 Window 中。设计背景见 [ADR-0001](adr/0001-buffer-as-shell-session.md)。

<p align="center">
  <img src="assets/screenshot-splits.png" alt="Pane-as-Session 垂直分屏" width="90%" />
</p>

- 在 Session Buffer 中不带文件参数执行 `:vsplit`、`:split`、`<C-w>v`、`<C-w>s`、`:vnew`、`:new`、`:tab split` 或 `:tabnew`，会自动创建继承当前 `cwd` 的独立新会话。
- 带文件路径的分屏（例如 `:vsplit src/main.rs`）以及在普通 File Buffer 发起的分屏保持标准 Vim 行为。
- 关闭某个 Session Buffer 的最后一个非浮窗 Window（`:q`、`<C-w>c`、`:tabclose` 或 `:only`）会结束该会话并删除其 Buffer。
- 原地切换 Buffer（`:e README.md` 或 `gf`）会把 Session Buffer 保留在后台，`:b#` 可切回。
- 也可以显式使用 `:NvshNew`、`:NvshSplit`、`:NvshVsplit` 或 `:NvshTabnew`。

## 作业控制

每个 Session Buffer 都支持交互式作业控制：

- `<C-z>` 挂起当前前台任务。
- `jobs` 列出运行中和已挂起的任务。
- `fg` 和 `bg` 把任务切回前台或后台继续运行。
- `%`、`%1`、`%?substr` 可直接引用任务。
- `disown`、`wait`、`kill %1` 用于管理任务生命周期。
- `:NvshDetach` 把后台任务分离为独立的 Session Buffer。

后台任务的输出隔离在自身的 Execution 输出块中，不会打断当前 Active Prompt。
