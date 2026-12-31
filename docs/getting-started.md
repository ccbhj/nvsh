# Getting started

[简体中文](getting-started.zh-CN.md) | [Docs index](README.md) | [Home](../README.md)

> [!WARNING]
> **Work in progress (early alpha).** `nvsh` is under active development. Expect rough edges and breaking changes before 1.0. Keep your current shell available as a fallback.

## Requirements

- Neovim 0.11 or newer (0.12 or newer enables semantic token highlighting in the active prompt)
- Rust 1.85 or newer (edition 2024)
- macOS or Linux (Windows is not supported yet)
- Optional: a [Nerd Font](https://www.nerdfonts.com/) if your prompt or plugins use icons

## Install

Download a prebuilt archive from [GitHub Releases](https://github.com/ccbhj/nvsh/releases) (macOS arm64/x86_64 and Linux x86_64/arm64), then verify the checksum and install `nvsh`:

```sh
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf nvsh-<version>-<target>.tar.gz
install -m 0755 nvsh-<version>-<target>/nvsh /usr/local/bin/nvsh
```

Or install from GitHub with Cargo:

```sh
cargo install --git https://github.com/ccbhj/nvsh
```

Or build from source:

```sh
git clone https://github.com/ccbhj/nvsh.git
cd nvsh
cargo build --release
install -m 0755 target/release/nvsh /usr/local/bin/nvsh
```

Check the installation:

```sh
nvsh --version
nvsh -c 'echo hello from nvsh'
```

You should see `nvsh 0.1.0` followed by `hello from nvsh`.

## First launch

Run `nvsh` in your terminal:

```sh
nvsh
```

`nvsh` starts Neovim with `NVIM_APPNAME=nvsh`, so it keeps its configuration and data separate from `~/.config/nvim`:

- Config file: `~/.config/nvsh/init.lua`
- Data, history, and plugins: `~/.local/share/nvsh/` (`history.jsonl` is stored here)

Copy the starter config to customize it:

```sh
mkdir -p ~/.config/nvsh
cp examples/init.lua ~/.config/nvsh/init.lua
```

## Command-line options

`nvsh` follows POSIX `sh` short-flag conventions. The flags `-h`, `-v`, and `-u` mean `hashall`, `verbose`, and `nounset`, not help, version, or init.

| Flag | Description |
| :--- | :--- |
| `-c COMMAND` | Run `COMMAND` non-interactively |
| `-s` | Read commands from standard input |
| `-i` | Force interactive mode |
| `-l`, `--login` | Act as a login shell |
| `--posix` | Enable POSIX mode with Bash-compatible builtins |
| `--sh` | Enable strict POSIX `sh` mode (same as `argv[0]=sh`) |
| `--no-rc`, `--norc` | Skip loading shell RC and `$ENV` files |
| `--noprofile` | Skip loading login profile files |
| `--init <PATH>` | Override the Neovim init script path |
| `--use-user-nvim` | Inherit `~/.config/nvim` instead of `~/.config/nvsh` |
| `--help` | Print help text |
| `-V`, `--version` | Print version information |

Standard POSIX flags (`-a`, `-b`, `-e`, `-f`, `-h`, `-m`, `-n`, `-t`, `-u`, `-v`, `-x`, `-C`, `-B`, `-H`, `-P`, and their `+` equivalents) plus `-o OPTION` and `+o OPTION` are also supported.

## Migrate from Bash, Zsh, or Fish

`nvsh` runs POSIX and Bash-compatible shell scripts and RC files.

### Migrate from Bash

Point `shell.rc` in `~/.config/nvsh/init.lua` at your existing `~/.bashrc`:

```lua
_G.nvsh_config = {
  shell = {
    rc = {
      { path = "~/.bashrc", optional = true },
    },
  },
}
```

### Migrate from Zsh or Fish

Copy portable exports, `PATH` entries, aliases, functions, and tool hooks into a POSIX or Bash file such as `~/.config/nvsh/rc.sh`, then load it with `shell.rc`:

```sh
# ~/.config/nvsh/rc.sh
export EDITOR='nvim'
export GOPATH="$HOME/go"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

# Initialize starship first because it sets PROMPT_COMMAND.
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

# Define aliases after plugin hooks.
alias vim='nvim'
alias gs='git status'
if command -v zoxide >/dev/null 2>&1; then
  alias cd='z'
fi
```

> [!TIP]
> Do not export `SHELL=/path/to/fish` or `SHELL=/bin/zsh` inside `rc.sh`. Leave `SHELL` aligned with a POSIX shell so child tools behave correctly.

## Next steps

- Read the [User guide](guide.md) to learn the buffer workflow.
- Read [Configuration and Lua API](configuration.md) to set up themes and optional Neovim plugins.
- Read [Architecture and verification](architecture.md) to learn how `nvsh` works internally.
