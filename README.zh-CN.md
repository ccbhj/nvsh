<div align="center">

<img src="docs/assets/nvsh-cover.png" alt="nvsh 封面图" width="100%" />

# nvsh

一个兼容 POSIX 和 Bash 的交互式 Shell，整个会话本身就是一个 Neovim Buffer。

[![状态: WIP](https://img.shields.io/badge/status-WIP%20%2F%20early%20alpha-orange.svg)](#项目状态)
[![许可证: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Neovim >= 0.11](https://img.shields.io/badge/neovim-%3E%3D%200.11-57A143.svg)](https://neovim.io/)
[![Rust](https://img.shields.io/badge/rust-edition%202024-DEA584.svg)](https://www.rust-lang.org/)

[English](README.md) | 简体中文

</div>

> [!WARNING]
> **项目开发中（early alpha）。** `nvsh` 仍在持续迭代，1.0 之前可能存在边角问题和破坏性变更。请保留现有主力 Shell 作为备用。

<p align="center">
  <img src="docs/assets/nvsh-demo.gif" alt="nvsh 交互演示" width="100%" />
</p>

## 为什么做 nvsh

大多数 Shell 只在当前命令行模拟 `vi-mode`，翻看历史输出仍要依赖终端回滚。复制路径或排查报错时，经常需要切换到鼠标。

`nvsh` 把 Neovim 作为兼容 POSIX 和 Bash 的 Shell 界面。历史命令、命令输出和当前输入区都在同一个 Neovim Buffer 中。

- **用 Vim 操作浏览和复制。** 直接使用 `hjkl` 移动、`/` 搜索、`[[` 和 `]]` 在命令块之间跳转、`vio` 选中输出并复制到任意寄存器。
- **历史区域只读。** 已提交的命令和输出块不可修改。在当前输入区按 `u` 不会影响历史输出。
- **按会话状态切换模式。** 空闲时按 `i` 或 `a` 编辑当前命令。命令运行时，Normal 模式仍可浏览和复制流式输出，按 `i` 或 `a` 会把按键直发给当前进程。`fzf`、`vim`、`htop` 等全屏 TUI 会自动进入透传模式，按 `<C-\><C-n>` 返回 Normal 模式。
- **复用 Neovim 插件生态。** 在独立的 `~/.local/share/nvsh` 环境中按需加载 Neovim 生态里的主题、状态栏、模糊搜索和跳转插件（均为可选插件，非内置）。
- **内置 Prompt LSP。** 仅针对当前输入区提供诊断、补全（builtin、alias、函数、环境变量和 `cwd` 路径）、悬浮文档（`K`）、格式化、换行缩进和语义高亮。
- **分屏即独立会话。** `:vsplit`、`:split`、`:vnew`、`:new`、`:tabnew` 会新建继承当前 `cwd` 的独立会话。关闭最后一个窗口时自动销毁该会话。
- **兼容 Bash。** 直接支持 POSIX 和 Bash 语法、RC 文件、作业控制和脚本执行。

## 实机截图

<table>
  <tr>
    <td width="50%"><img src="docs/assets/screenshot-prompt-lsp.png" alt="Prompt LSP 语义高亮与补全" width="100%" /></td>
    <td width="50%"><img src="docs/assets/screenshot-buffer-vim.png" alt="统一 Buffer 折叠与 Shell 文本对象" width="100%" /></td>
  </tr>
  <tr>
    <td align="center">内置 Prompt LSP 高亮与补全</td>
    <td align="center">折叠（<code>za</code>）与行选（<code>vio</code>）</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/assets/screenshot-telescope.png" alt="在 nvsh 中运行可选插件 telescope.nvim" width="100%" /></td>
    <td width="50%"><img src="docs/assets/screenshot-splits.png" alt="Pane-as-Session 垂直分屏" width="100%" /></td>
  </tr>
  <tr>
    <td align="center">可选插件（<code>telescope.nvim</code>、<code>lualine</code>）</td>
    <td align="center"><code>:vsplit</code> 独立会话</td>
  </tr>
</table>

## 环境要求

- Neovim 0.11 及以上（推荐 0.12 及以上以启用语义高亮）
- Rust 1.85 及以上（edition 2024）
- macOS 或 Linux
- 可选：若提示符或插件使用图标，请安装 [Nerd Font](https://www.nerdfonts.com/)

## 安装

从 [GitHub Releases](https://github.com/ccbhj/nvsh/releases) 下载对应平台的预编译包（支持 macOS arm64/x86_64 和 Linux x86_64/arm64），解压后安装：

```sh
tar -xzf nvsh-<version>-<target>.tar.gz
install -m 0755 nvsh-<version>-<target>/nvsh /usr/local/bin/nvsh
```

或使用 Cargo 从 GitHub 安装：

```sh
cargo install --git https://github.com/ccbhj/nvsh
```

或从源码构建：

```sh
git clone https://github.com/ccbhj/nvsh.git
cd nvsh
cargo build --release
install -m 0755 target/release/nvsh /usr/local/bin/nvsh
```

## 快速开始

在终端运行：

```sh
nvsh
```

`nvsh` 通过 `NVIM_APPNAME=nvsh` 加载 `~/.config/nvsh/init.lua`，不会改动 `~/.config/nvim`。可以先复制示例配置：

```sh
mkdir -p ~/.config/nvsh
cp examples/init.lua ~/.config/nvsh/init.lua
```

最小 `~/.config/nvsh/init.lua` 示例：

```lua
_G.nvsh_config = {
  lsp = {
    enabled = true,
    autotrigger = true, -- 若使用 blink.cmp 或 nvim-cmp，设为 false
  },
  shell = {
    rc = {
      { path = "~/.bashrc", optional = true },
    },
  },
}

vim.opt.termguicolors = true
vim.opt.ignorecase = true
vim.opt.smartcase = true
```

可选插件配置示例见 [快速入门](docs/getting-started.zh-CN.md) 和 [配置与 Lua API](docs/configuration.zh-CN.md)。

## 常用按键与命令

| 操作 | 按键或命令 |
| :--- | :--- |
| 编辑当前输入区（空闲）或进入透传模式（运行中） | `i`、`a`、`I` 或 `A` |
| 退出透传模式并返回 Normal 模式 | `<C-\><C-n>` |
| 挂起或中断运行中的命令 | `<C-z>` 或 `<C-c>` |
| 将历史命令复制到当前输入区 | `e` |
| 重放光标所在历史命令 | `<CR>`（Normal 模式） |
| 在命令块之间跳转 | `[[` 或 `]]` |
| 折叠或展开某次执行输出 | `za` |
| Shell 文本对象（输出、命令、参数、管道段） | `io`/`ao`、`ic`/`ac`、`ia`/`aa`、`ip`/`ap` |
| 将选中输出通过管道交给新命令 | Visual `!` 或 `:NvshPipe <cmd>` |
| 从输出块填充 Quickfix 列表 | `:NvshQuickfix [cmd_id]` |
| 并排对比两次执行输出 | `:NvshDiff [id_a] [id_b]` |
| 打开可编辑的跨会话历史 Buffer | `:NvshHistory` 或 `q$` |
| 清空当前会话 Buffer | `:NvshClear` 或 `:clear` |
| 新建会话窗口、分屏或标签页 | `:NvshNew`、`:NvshSplit`、`:NvshVsplit`、`:NvshTabnew` |
| 将后台任务分离为独立会话 | `:NvshDetach` |

## 项目状态

`nvsh` 目前处于 WIP（early alpha）阶段。当前进展：

- 支持 macOS 和 Linux，包含单元测试、集成测试、POSIX 一致性测试和 `proptest` 属性测试。
- 使用 TLA+ 建模并用 TLC 验证了四份协议（`BufferBlocks`、`SessionProtocol`、`PtyLeaderProtocol` 和 `PromptLspProtocol`）。
- 支持交互式编辑、Prompt LSP、作业控制，以及无头 POSIX 和 Bash 脚本执行。

1.0 之前已知的限制：

- Lua 配置格式与 `_G.nvsh` API 仍可能调整。
- 暂不支持 Windows。
- 部分终端与第三方 Neovim 插件组合的边角问题仍在修复。

本地运行完整校验套件：

```sh
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test --test domain_workspace -- --test-threads=1
XDG_CONFIG_HOME=/tmp/nvsh_empty_xdg cargo test
cargo clippy --all-targets -- -D warnings
./scripts/verify-all.sh
```

## 许可证

[MIT](LICENSE)
