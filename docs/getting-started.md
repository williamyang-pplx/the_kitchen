# Your first Kitchen session

The Kitchen works with an existing Git checkout. A **workspace** is a sidebar entry for that checkout.
A **tab** is a terminal session on the same host. A **worktree** gives a branch its own directory.

## Install and check the app

1. On macOS, install the Apple Command Line Tools with `xcode-select --install` if necessary.
2. Install [stable Rust](https://rustup.rs/) and [tmux](https://github.com/tmux/tmux/wiki/Installing). With Homebrew, use `brew install tmux`.
3. Check the tools in Terminal:

   ```sh
   cargo --version
   git --version
   tmux -V
   ```

4. If you do not have the source, clone the repository:

   ```sh
   git clone https://github.com/williamyang-pplx/the_kitchen.git
   cd the_kitchen
   ```

5. In the Kitchen source directory, run `scripts/install.sh`. The installer opens the app or restarts the installed version.
6. After the window opens, run these commands in Terminal:

   ```sh
   export PATH="$HOME/.local/bin:$PATH"
   kitchenctl ping
   kitchenctl plugin list
   ```

`ping` reports the Kitchen version. An empty plugin list is normal.
Kitchen keeps the workspace database in `~/.kitchen/kitchen.db` and uses a separate tmux server on each host.
Run `tmux -L kitchen ls` to list sessions on the current host.
To keep the CLI on your path, add the `export` line to your shell startup file.
If a real file already occupies `~/.local/bin/kitchenctl`, the installer leaves it in place.
The matching CLI is in `~/Applications/The Kitchen.app/Contents/MacOS/kitchenctl`.

The installer uses a local signing identity if available. Otherwise it signs the app ad hoc.
If macOS asks for folder access after each rebuild, see [the signing helper](../scripts/make-signing-cert.sh).

## Try an isolated change

Use a small repository with at least one commit. For a repository without commits, isolated tabs require Git 2.42 or newer.

1. Press **⌘N**. Select **local** and enter the checkout path, such as `~/Projects/demo`.
2. Press **⌘T**. Enter `first change` as the tab name. Choose **Shell** if the dialog offers an agent.
3. In the new terminal, create and stage a temporary file:

   ```sh
   export PATH="$HOME/.local/bin:$PATH"
   kitchenctl identify
   git status --short --branch
   demo=$(mktemp kitchen-demo-XXXXXXXX)
   printf 'Kitchen demo\n' > "$demo"
   git add -- "$demo"
   ```

4. Press **⌘.**. The viewer shows the new file in the changed-files list.
5. Press **⌘.** again. Press **⌘I** to open the workspace checkout. If an agent appears in the dialog, select **Shell**.
6. Run `git status --short --branch`. The staged file belongs to the first tab's worktree.
7. To undo the demo, return to the first terminal. Remove only the temporary file you created:

   ```sh
   git restore --staged -- "$demo"
   rm -- "$demo"
   ```

To use the CLI instead, run these commands from the project directory in an ordinary terminal outside the Kitchen:

```sh
kitchenctl workspace new --repo .
kitchenctl tab new --title 'first change' --no-agent
kitchenctl worktree list --status
```

Inside a Kitchen tab, the CLI normally targets the caller. Switching the window to another workspace does not change that caller.
Use `--workspace ID` to target the new workspace explicitly.

## Choose a checkout

| Action | Where work happens |
|---|---|
| **⌘T** or `kitchenctl tab new` | A new sibling directory named `<repo>-<slug>` with a new branch. Collisions get a numeric suffix. |
| **⌘I** or `kitchenctl tab new --main-checkout` | The checkout you opened as a workspace. The alias `--read` does **not** prevent edits. |
| `kitchenctl tab new --branch feature/search` | The existing branch. Kitchen reuses its checkout or open tab when possible. |

A new branch normally starts at the last fetched `origin/<default>`.
Kitchen refreshes that reference every five minutes and when you open the edit-tab dialog.
Uncommitted changes in the workspace do not transfer to the new branch.
Without a remote default, Kitchen uses the local starting commit or an empty tree. The viewer includes subsequent commits in the tab's diff.

An existing local branch can open offline. A successful upstream refresh can fast-forward an existing checkout.
If the histories diverge, resolve the divergence in Git. Kitchen does not merge divergent histories for you.

## Navigate and review

| Where | Keys | Action |
|---|---|---|
| Window | **⌘J** / **⌘K** | Next / previous workspace |
| Window | **⌘H** / **⌘L**, **⌘1**–**⌘8**, **⌘9** | Previous / next tab, numbered tab, last tab |
| Window | **⌘R** / **⌘⇧R** | Rename the tab / workspace |
| Terminal | **⌘-click**, **⌘V** | Open a file or URL, or paste clipboard content. Dropped files and images paste as paths. |
| Viewer | **⌘P**, **⌘B**, **⌥H** / **⌥L** | Find a file, toggle the file list, or focus the list / code |
| File list | `j` / `k`, **Enter**, `-`, `a` | Move, open, go up, or switch between changes and all files |
| Code | **⌘D**, `]c` / `[c`, **⌥J** / **⌥K** | Toggle diff, change hunk, change file |
| Code | `gd`, `gr`, **Ctrl-O**, **Ctrl-I** | Definition, references, jump back, jump forward |
| Code | `/`, `?`, `n` / `N`, `zo` / `zc`, `zR` / `zM` | Search, repeat search, open / close one fold or all folds |
| Code | **⌘O** | Show symbol signatures. AI summaries require `summary_model`. |
| Viewer or plan | **⌘⇧A**, **⌘Esc** | Ask an available agent about a selection or return to the terminal |
| Terminal | **⌘D** | Open the dashboard if a plugin provides timers, sections or a dashboard handler |

With no changes, the viewer opens the first existing folder in `viewer_default_dirs`, or the repository root.
The file finder accepts space-separated terms. Uppercase letters make the search case-sensitive.
Without a language server, `gd` and `gr` use text and symbol search.

Drag workspaces or tabs to reorder them. Right-click a workspace to pin it or move it to **Services**.
Services appear at the bottom of the sidebar. Plugins can attach behavior to this group.

## Add an agent or plugin

Install and sign in to [Claude Code](https://code.claude.com/docs/en/quickstart) or [OpenCode](https://opencode.ai/docs/) on the workspace host.
For OpenCode v2, configure a default model before you send an initial task or prompt.

```sh
kitchenctl workspace bootstrap
kitchenctl harness list
kitchenctl tab new --task 'Plan how to add a retry test'
```

Press **⌘⇧I** to review the plan. See [agent workflows](agent-workflows.md) for feedback, handoffs and recovery.
To install one extension, see [the plugin quick start](plugins.md#quick-start).
For GitHub review and Slack, see [optional integrations](integrations.md).

## Customize the workspace

The three settings files live on the Mac. Create only the files you need.

| File | Purpose | Apply a change |
|---|---|---|
| `~/.kitchen/settings.toml` | App preferences, agents, checkout defaults and optional host setup | Restart the app. `kitchenctl harness use` takes effect immediately. |
| `~/.kitchen/keybindings.toml` | Shortcut overrides | Save the file. Kitchen reloads it automatically. |
| `~/.kitchen/plugins.toml` | Per-plugin settings | Run `kitchenctl plugin reload NAME` on the Mac. |

For example, put these top-level entries in `settings.toml`:

```toml
branch_prefix = "team/"
viewer_default_dirs = ["src", "lib"]
relative_line_numbers = false
```

For a shortcut override, put this in `keybindings.toml`:

```toml
[global]
quit = ["cmd+shift+q"]
```

Each entry replaces all default keys for one action. Use `[]` to remove a binding.
The most specific section wins. For example, **⌘D** toggles the diff in the viewer.
If a change is invalid, the app keeps the last valid keymap. Press **⌘/** to inspect the active bindings.
See [all default bindings](../crates/kitchen-app/assets/keybindings.toml) and [all app settings](harnesses.md#settingstoml).

## Remote workspaces

Use a trusted Linux host. Its `kitchenctl` socket relays commands to the Mac app.
The repository and tmux sessions live on the remote host. The Mac stores the workspace list and runs the plugin host.

1. On the Mac, install Zig, rustup and `cargo-zigbuild` (`cargo install cargo-zigbuild`).
2. In the Kitchen source directory, run `scripts/install.sh --linux`.
3. Configure an SSH alias in `~/.ssh/config`. Check the connection and tools:

   ```sh
   ssh -o BatchMode=yes my-server 'uname -sm && git --version && tmux -V'
   ```

4. Use an existing checkout on that host. Quote the path so the remote host expands `~`:

   ```sh
   kitchenctl workspace new --host my-server --repo '~/project' --name remote-demo
   kitchenctl tab new --workspace remote-demo --no-agent
   ```

5. In the remote tab, run `~/.kitchen/bin/kitchenctl ping` to check the relay.

The Mac uploads the matching Linux CLI for x86-64 or ARM64. Agent executables must also exist on that host.
Dropped files and clipboard images go to `~/.kitchen/attachments` on that host before Kitchen pastes their paths.
If setup fails, fix the reported error. Then run `kitchenctl workspace bootstrap --workspace remote-demo` on the Mac.

## Close, recover and clean up

- **⌘W** in the terminal ends the tab's tmux session and any agent in it. The files and branch remain.
- **⌘⇧T** reopens the most recently closed tab in that workspace during the same app run.
- **⌘Q** quits the app. Open tabs normally reconnect to their tmux sessions on the next launch.
- Removing a workspace ends its tab sessions. The repository and worktrees remain on disk.

Before you remove a worktree, inspect `kitchenctl worktree list --status` and save any changes.
Close the tab first. Then run `kitchenctl worktree remove /absolute/path/to/worktree`.
The list includes worktrees from other tools. `--force` discards uncommitted changes.

## Troubleshooting

| Symptom | Next step |
|---|---|
| `kitchenctl` is missing | Check `~/.local/bin` on `PATH`. Run `~/.local/bin/kitchenctl ping`. |
| The CLI cannot reach the app | Open `~/Applications/The Kitchen.app`. Check `KITCHEN_SOCKET_PATH` and the [offline rules](cli.md#transport). |
| A tab fails to start | Check Git and tmux on that host. Use **⌘⇧P → workspace: retry setup**. If the error names an existing branch, reopen it with `--branch`. |
| A preferred agent is unavailable | Check `kitchenctl harness list`. Choose **Shell** or run `kitchenctl harness use auto`. |
| A command or dashboard is missing | Check `kitchenctl plugin list`. A clean install has no plugin commands. |
| Settings appear to reset | Check the startup error. One invalid or unknown key can cause Kitchen to ignore the entire settings file. |
