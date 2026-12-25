# The Kitchen

The Kitchen is a macOS app for parallel terminal and coding-agent sessions.
Open a Git repository, give each task its own worktree, and review the changes beside the terminal.
You can also work in the original checkout or on a trusted Linux host over SSH.

**[First session for users](docs/getting-started.md)** · **[First session for agents](docs/agent-workflows.md)** · **[Upgrading an existing installation](docs/harnesses.md#upgrading-a-configured-kitchen)**

## Install on a Mac

Install the Apple Command Line Tools, current stable Rust with Cargo, Git and tmux.
From the Kitchen source directory, run:

```sh
scripts/install.sh
```

The installer builds and opens `~/Applications/The Kitchen.app`.
It links `kitchenctl` into `~/.local/bin`. A new installation has no Kitchen plugins.
You can use a shell without an AI account, a GitHub login, or a settings file.

1. Press **⌘N**. Enter the path of a Git checkout.
2. Press **⌘T**. Name the task and choose **Shell** or the detected agent.
3. Press **⌘.** to inspect the files and changes. Press **⌘.** again to return to the terminal.
4. Press **⌘/** for shortcuts or **⌘⇧P** for commands.

**⌘I** opens the workspace checkout directly. Changes there affect every tab that shares that checkout.
Closing a tab ends its tmux session but keeps the worktree and branch. Quitting the app leaves tmux sessions running.

## Choose a workflow

| Goal | Start here |
|---|---|
| Open a second branch, find files, compare changes, or customize keys | [User guide](docs/getting-started.md) |
| Run Claude Code or OpenCode, review a plan, or pass a task to another tab | [Agent workflows](docs/agent-workflows.md) |
| Configure agent preferences, summaries, Git optimizations, or personal instructions | [Settings](docs/harnesses.md#settingstoml) |
| Connect to a Linux host | [SSH setup](docs/getting-started.md#remote-workspaces) |
| Automate the app from a terminal or script | [CLI and socket API](docs/cli.md) |
| Review GitHub pull requests or configure Slack helpers | [Optional integrations](docs/integrations.md) |
| Install one plugin or write a Lua command | [Plugin guide and API](docs/plugins.md) |
| Add a new agent adapter | [Harness development](docs/harnesses.md#adding-a-harness) |
| Build and test a separate, hidden instance | [Testing guide](docs/testing.md) |

## Installation choices

| Command | Result |
|---|---|
| `scripts/install.sh` | Mac app and CLI. Upgrades retain Linux support if the installed bundle includes it. |
| `scripts/install.sh --linux` | Also build the x86-64 and ARM64 Linux CLIs. Requires rustup, Zig and cargo-zigbuild. |
| `scripts/install.sh --no-linux` | Install a Mac-only bundle, even on an upgrade. |
| `scripts/install.sh --no-restart` | Install without quitting or opening the app. |
| `scripts/install.sh --no-bundle` | Build locally and link the CLI to the release build in this checkout. |
| `scripts/build-cli-linux.sh` | Build only the Linux CLIs for development. |

The installer preserves existing plugins. The optional `--with-plugins` flag links the entire repository collection, including automated cleanup and login synchronization.
[Review the plugin list](docs/plugins.md#repository-plugins) before you use this flag.

## Source layout

| Path | Contents |
|---|---|
| `crates/kitchen-app` | Desktop UI, viewer, Lua runtime and socket server |
| `crates/kitchenctl` | CLI, [embedded agent guide](crates/kitchenctl/src/guide.md) and SSH relay |
| `crates/kitchen-core` | Git, local and SSH hosts, tmux, SQLite and host setup |
| `crates/kitchen-harness`, `harnesses/` | Agent adapters and their build-time manifests |
| `crates/kitchen-proto` | Shared API types, target selection and tmux commands |
| `crates/kitchen-symbols` | Symbol extraction for the viewer |
| `plugins/` | Optional plugins and examples |

The UI owns the terminals and panels. The UI, API and background jobs share `Engine`.
The engine sends `UiCommand` messages to the UI thread. Keep slow work outside state locks.
