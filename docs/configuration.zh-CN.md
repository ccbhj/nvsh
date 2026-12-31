# 配置与 Lua API

[English](configuration.md) | [文档索引](README.md) | [首页](../README.zh-CN.md)

> [!WARNING]
> **项目开发中（early alpha）。** `_G.nvsh_config` 和 `_G.nvsh` API 在 1.0 之前仍可能调整。

## 配置隔离

默认情况下，`nvsh` 以 `NVIM_APPNAME=nvsh` 启动 Neovim，配置与日常 IDE 环境分开：

- 启动脚本：`~/.config/nvsh/init.lua`
- 历史记录：`~/.local/share/nvsh/history.jsonl`
- 插件目录（使用 `lazy.nvim` 时）：`~/.local/share/nvsh/lazy/`

传入 `--use-user-nvim` 会继承 `~/.config/nvim`，传入 `--init <PATH>` 会加载指定的启动脚本。

## `_G.nvsh_config` 配置项

在 `~/.config/nvsh/init.lua` 顶层设置 `_G.nvsh_config`。`nvsh` 会在创建首个会话前读取它，不需要包在 autocmd 中。

```lua
_G.nvsh_config = {
  statusline = true, -- 使用 lualine.nvim 或自定义状态栏时设为 false
  lsp = {
    enabled = true,
    autotrigger = true, -- 若使用 blink.cmp 或 nvim-cmp，设为 false
  },
  shell = {
    -- 每个新会话自动加载的 RC 文件（默认 false）：
    --   false                                                    -- 禁用
    --   true                                                     -- 若存在则加载 ~/.bashrc
    --   "~/.nvshrc"                                              -- 加载单个必需文件
    --   { "~/.bashrc", { path = "~/.nvshrc", optional = true } } -- 按顺序加载列表
    rc = false,
  },
  -- 可选：非文本 Execution 装饰钩子（不修改 Buffer 原文）：
  decorate_execution = function(buf, meta)
    -- meta 包含 status、exit_code、duration_ms、cwd 等字段
  end,
}
```

| 字段 | 类型 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `statusline` | `boolean` | `true` | 是否启用内置状态栏；使用 `lualine.nvim` 时设为 `false` |
| `lsp.enabled` | `boolean` | `true` | 是否为每个 Session Buffer 挂载内置 Prompt LSP |
| `lsp.autotrigger` | `boolean` | `true` | 输入时是否自动弹出 Prompt LSP 补全菜单 |
| `shell.rc` | `boolean \| string \| table` | `false` | 新建会话时按顺序加载的 RC 文件 |
| `decorate_execution` | `function(buf, meta)` | `nil` | 通过 extmark 或 sign 装饰执行块，不改动 Buffer 文本 |

## 可选第三方 Neovim 插件

下列插件均非 `nvsh` 内置，需自行安装并按需加载，以保持启动速度：

- **`folke/tokyonight.nvim`**：提供深色配色及匹配的浮窗高亮（`NormalFloat`、`FloatBorder` 和 `Telescope*`）。
- **`nvim-lualine/lualine.nvim`**：可为每个分屏窗格渲染独立状态栏。将 `_G.nvsh_config.statusline = false` 且 `globalstatus = false`，再从 `_G.nvsh.get_session(0)` 读取 `cwd`、`#seq` 和 `exit:<code>`。
- **`folke/flash.nvim`**：在 Normal 和 Visual 模式下提供跨输出跳转标签。
- **`nvim-telescope/telescope.nvim`**：对接 `_G.nvsh` 的浮窗选择器：
  - Insert 模式下按 `<C-r>` 打开去重历史选择器，选中后调用 `_G.nvsh.set_prompt`。
  - Insert 模式下按 `<C-t>` 在 `sess.cwd` 中选文件，选中后调用 `_G.nvsh.insert_prompt`。
  - Insert 或 Normal 模式下按 `<M-c>` 选择目录，选中后调用 `_G.nvsh.submit("cd ...")`。

<p align="center">
  <img src="assets/screenshot-telescope.png" alt="在 nvsh 中运行可选插件 telescope.nvim" width="90%" />
</p>

## 公开 Lua API（`_G.nvsh`）

| 函数 | 说明 |
| :--- | :--- |
| `_G.nvsh.setup(opts)` | 应用或更新 `nvsh` 配置 |
| `_G.nvsh.get_session(buf)` | 返回 `buf`（`0` 表示当前）的会话快照（`seq`、`cwd`、`lifecycle`、`last_exit_code` 等） |
| `_G.nvsh.get_execution(buf, row0)` | 返回覆盖第 `row0` 行（从 0 开始）的 Execution 元数据 |
| `_G.nvsh.get_executions(buf)` | 返回 `buf` 中按顺序排列的 Execution 元数据列表 |
| `_G.nvsh.get_history()` | 返回跨会话命令历史数组 |
| `_G.nvsh.set_prompt(text, opts)` | 替换 Active Prompt 文本（`opts` 支持 `buf`、`enter_insert`） |
| `_G.nvsh.insert_prompt(text, opts)` | 在 Active Prompt 光标或 `{ row, col }` 处插入文本 |
| `_G.nvsh.submit(command, opts)` | 把 `command` 作为新的 Execution 提交执行（`opts` 支持 `buf`、`stdin`） |

## 生命周期事件（`User` Autocmds）

通过 `vim.api.nvim_create_autocmd("User", { pattern = ... })` 订阅：

- `NvshSessionCreated`：新 Session Buffer 初始化完成（`buf`、`cwd`）。
- `NvshCommandSubmitted`：Active Prompt 提交新命令。
- `NvshCommandFinished`：命令执行结束（`buf`、退出码和元数据）。
- `NvshCwdChanged`：会话工作目录发生变化（`buf`、`cwd`）。
- `NvshJobBackgrounded`：命令转入后台（`buf`、`cmd_id`）。
- `NvshPassthroughEnter`：进入原始 PTY 透传模式（`buf`）。
- `NvshPassthroughLeave`：从透传模式返回 Normal 模式（`buf`）。

完整示例见 [`examples/init.lua`](../examples/init.lua)。
