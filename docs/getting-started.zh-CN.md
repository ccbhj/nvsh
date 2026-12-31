# 快速入门

[English](getting-started.md) | [文档索引](README.md) | [首页](../README.zh-CN.md)

> [!WARNING]
> **项目开发中（early alpha）。** `nvsh` 仍在持续迭代，1.0 之前可能存在边角问题和破坏性变更。请保留现有主力 Shell 作为备用。

## 环境要求

- Neovim 0.11 及以上（推荐 0.12 及以上以启用语义高亮）
- Rust 1.85 及以上（edition 2024）
- macOS 或 Linux（暂不支持 Windows）
- 可选：若提示符或插件使用图标，请安装 [Nerd Font](https://www.nerdfonts.com/)

## 安装

从 [GitHub Releases](https://github.com/ccbhj/nvsh/releases) 下载对应平台的预编译包（支持 macOS arm64/x86_64 和 Linux x86_64/arm64），校验后安装：

```sh
sha256sum -c SHA256SUMS --ignore-missing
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

验证安装：

```sh
nvsh --version
nvsh -c 'echo hello from nvsh'
```

终端应依次输出 `nvsh 0.1.0` 和 `hello from nvsh`。

## 首次启动

在终端运行：

```sh
nvsh
```

`nvsh` 以 `NVIM_APPNAME=nvsh` 启动 Neovim，配置和数据与 `~/.config/nvim` 隔离：

- 配置文件：`~/.config/nvsh/init.lua`
- 数据、历史和插件：`~/.local/share/nvsh/`（包含 `history.jsonl`）

复制示例配置后即可按需调整：

```sh
mkdir -p ~/.config/nvsh
cp examples/init.lua ~/.config/nvsh/init.lua
```

## 命令行参数

`nvsh` 遵循 POSIX `sh` 短参数规范。`-h`、`-v`、`-u` 分别代表 `hashall`、`verbose`、`nounset`，不是 help、version、init。

| 参数 | 说明 |
| :--- | :--- |
| `-c COMMAND` | 非交互执行 `COMMAND` |
| `-s` | 从标准输入读取命令 |
| `-i` | 强制进入交互模式 |
| `-l`, `--login` | 作为登录 Shell 启动 |
| `--posix` | 启用 POSIX 模式并保留 Bash 兼容 builtin |
| `--sh` | 启用严格 POSIX `sh` 模式（等同 `argv[0]=sh`） |
| `--no-rc`, `--norc` | 跳过加载 RC 和 `$ENV` 文件 |
| `--noprofile` | 跳过加载登录 profile 文件 |
| `--init <PATH>` | 覆盖 Neovim init 脚本路径 |
| `--use-user-nvim` | 继承 `~/.config/nvim`，不使用 `~/.config/nvsh` |
| `--help` | 打印帮助信息 |
| `-V`, `--version` | 打印版本号 |

同时支持 POSIX 标准开关（`-a`、`-b`、`-e`、`-f`、`-h`、`-m`、`-n`、`-t`、`-u`、`-v`、`-x`、`-C`、`-B`、`-H`、`-P` 及其 `+` 形式）以及 `-o OPTION` 和 `+o OPTION`。

## 从 Bash、Zsh 或 Fish 迁移

`nvsh` 兼容 POSIX 和 Bash 语法及 RC 文件。

### 从 Bash 迁移

在 `~/.config/nvsh/init.lua` 中把 `shell.rc` 指向 `~/.bashrc`：

```lua
_G.nvsh_config = {
  shell = {
    rc = {
      { path = "~/.bashrc", optional = true },
    },
  },
}
```

### 从 Zsh 或 Fish 迁移

把可移植的环境变量、`PATH`、别名、函数和工具钩子放进 POSIX 或 Bash 文件（例如 `~/.config/nvsh/rc.sh`），再通过 `shell.rc` 加载：

```sh
# ~/.config/nvsh/rc.sh
export EDITOR='nvim'
export GOPATH="$HOME/go"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

# starship 会设置 PROMPT_COMMAND，建议先初始化
if command -v starship >/dev/null 2>&1; then
  eval "$(starship init bash)"
fi

if command -v mise >/dev/null 2>&1; then
  eval "$(mise activate bash)"
fi

if command -v direnv >/dev/null 2>&1; then
  eval "$(direnv hook bash)"
fi

if command -v zoxide >/dev/null 2>&1; then
  eval "$(zoxide init bash)"
fi

# 在工具钩子之后定义别名
alias vim='nvim'
alias gs='git status'
if command -v zoxide >/dev/null 2>&1; then
  alias cd='z'
fi
```

> [!TIP]
> 不要在 `rc.sh` 中导出 `SHELL=/path/to/fish` 或 `SHELL=/bin/zsh`，以免子工具误判当前 Shell 类型。

## 下一步

- 阅读 [使用指南](guide.zh-CN.md) 了解 Buffer 会话工作流。
- 阅读 [配置与 Lua API](configuration.zh-CN.md) 配置主题和可选第三方插件。
- 阅读 [架构与验证](architecture.zh-CN.md) 了解内部实现和形式化验证。
