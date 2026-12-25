# kitchenctl reference

`kitchenctl` controls the Mac app from a local or remote shell. Start with the
[user guide](getting-started.md) or [agent workflows](agent-workflows.md). Use `kitchenctl help` and `kitchenctl tab new --help` for syntax.

```sh
kitchenctl ping
kitchenctl --json identify
kitchenctl --json workspace list
kitchenctl guide
```

A workspace is a Git checkout. A tab is a tmux session in a checkout. A viewer can show a separate PR checkout.
A harness connects an agent to a tab. The built-in adapters do not require Kitchen plugins.

## Transport

The CLI uses newline-delimited JSON over a Unix socket. A request and its response share a numeric ID.
For example, `kitchenctl --json rpc system.ping '{}'` sends a request like this:

```json
{"id":1,"method":"system.ping","params":{},"caller":{}}
```

The socket returns an envelope. The CLI prints only `result` for a successful `--json` call.

```json
{"id":1,"ok":true,"result":{"pong":true,"version":"0.1.0"}}
```

See [wire types](../crates/kitchen-proto/src/lib.rs) and [API handlers](../crates/kitchen-app/src/api.rs).

- **Socket order:** `--socket PATH`, then `KITCHEN_SOCKET_PATH`, then `kitchen.sock` under `KITCHEN_STATE_DIR` (default `~/.kitchen`). The socket flag does not move settings or logs.
- **SSH relay:** The Mac starts `kitchenctl __relay` on each remote host. Connect only to trusted hosts. Each frame has a numeric `rid` and a `line` string. The relay sends requests on stdout and reads responses on stdin. It pings the app every 10 seconds. After 20 seconds without a reply, it reports an error to clients, removes its socket and exits. The app retries after 2 to 60 seconds.
- **Offline mode:** If the client cannot connect, `tab.list`, `tab.send`, `tab.send_key` and `tab.read_screen` can use local tmux sessions. The CLI reads `tabs.json` beside the socket and prints a note on stderr. The app updates this file on startup, workspace and tab changes, and relay connection. Offline mode only covers tabs on this host. The CLI never replays a sent request after a lost response.
- `KITCHEN_WORKSPACE_ID` and `KITCHEN_TAB_ID` supply `caller.workspace_id` and `caller.tab_id`. `identify` reports both the caller and the Mac's focused IDs.

## Handles

Use `-w` / `--workspace` and `-t` / `--tab` where the command accepts them.
Workspace handles include an ID, `workspace:N`, `N` (1-based sidebar order) or a name.
Tab handles include an ID, `tab:N`, `N` (1-based within a workspace), title or tmux session name.

A tab ID resolves across workspaces. A title or index resolves within the target workspace.
Without a target, most commands use the caller first and the window selection second.
With only `-w`, tab operations use that workspace's selected tab. Offline, nothing is selected.
Outside a tab, pass `--tab` for offline tab operations and `--workspace` for `tab list`.

In the tables, `W` and `T` mean workspace and tab handles. Commands with `[-t T]` also accept `[-w W]`.
`workspace select`, `workspace close` and `tab select` take the target as a positional argument.

## Output and exit status

The default output is text. `--json` prints structured results for API commands and `guide`. `plugin logs` always prints text.

| Exit | Meaning |
|---|---|
| `0` | Success. For asynchronous commands this can mean that Kitchen accepted the request. |
| `1` | App refusal or local command error. An API refusal also prints `{"ok":false,"error":"…"}` on stdout with `--json`. |
| `2` | Invalid arguments or input. |
| `3` | The connection failed and offline mode could not serve the request, or the reply was lost. |

After a lost reply, check the result before repeating a command that changes state.

## Commands

### App and workspaces

| Command | API method | Notes |
|---|---|---|
| `ping` | `system.ping` | |
| `identify` | `system.identify` | caller workspace/tab, worktree, branch, plan file; focused ids |
| `guide` | — | agent guide markdown; `--json` → `{topic, format, content}` |
| `rpc <method> [json]` | any | raw call |
| `workspace list` / `workspace ls` | `workspace.list` | List workspaces and their tabs. |
| `workspace current` | `workspace.current` | |
| `workspace new --repo P [--host H] [--name N] [--service]` | `workspace.create` | Local paths resolve from the caller's working directory. For SSH use an absolute path or quoted `'~/project'`. Setup runs in the background. `--service` places the workspace under Services. |
| `workspace select W` / `workspace next` / `workspace prev` | `workspace.select` / `workspace.next` / `workspace.prev` | ⌘J / ⌘K |
| `workspace rename NAME [-w W]` | `workspace.rename` | |
| `workspace service [-w W] [--off]` | `workspace.set_service` | Move the workspace into Services. Use `--off` to move it back. |
| `workspace close W` | `workspace.close` | ends tmux sessions; repo + worktrees stay |
| `workspace read [-w W \| --all]` | `workspace.mark_read` | clears the yellow unread dots; marks the tabs' notifications read |
| `workspace bootstrap [-w W]` | `workspace.bootstrap` | refresh tool detection and optional dotfiles; install kitchenctl and start the SSH relay on remote hosts |

### Tabs and worktrees

| Command | API method | Notes |
|---|---|---|
| `tab list [-w W]` (alias `tab ls`) | `tab.list` | Includes the harness and activity state when available. |
| `tab new [OPTIONS] [-w W]` | `tab.create` | Start a tab from the remote default or local HEAD. See [all launch options](#tab-creation-and-targeting). |
| `tab select T [-w W]` | `tab.select` | ⌘1…⌘8, ⌘9 last tab |
| `tab rename TITLE [-t T]` | `tab.rename` | |
| `tab close [-t T]` | `tab.close` | ends the tmux session; worktree stays |
| `tab send TEXT [--enter] [-t T]` | `tab.send` | `-` reads stdin; multi-line text is pasted as one bracketed paste |
| `tab send-key KEY… [-t T]` | `tab.send_key` | tmux key names: `Enter`, `Escape`, `C-c`, `Up` |
| `tab read-screen [--scrollback N] [-t T]` | `tab.read_screen` | Print terminal text. The JSON result has `id` and `text`. |
| `worktree list [--status] [-w W]` (alias `ls`) | `worktree.list` | role (main/edit/spare), branch, owning tab, whether a viewer uses it (an open PR in a tab's ⌥S menu, or on screen), dirty with `--status` |
| `worktree remove PATH [--force] [-w W]` | `worktree.remove` | Refuses Git's main checkout and worktrees with an open tab in that workspace. `--force` discards uncommitted changes. |

### Plugins and viewer

| Command | API method | Notes |
|---|---|---|
| `plugin list` / `plugin ls` | `plugin.list` | List plugins, status and commands. |
| `plugin reload [NAME]` | `plugin.reload` | Mac only. Reload one plugin or all. Run this after editing `plugins.toml`. |
| `plugin run COMMAND [-t T]` | `plugin.run` | The app uses the calling tab or the focused tab. It currently ignores `-t` and `-w` for this command. Remote calls require `remote = true`. |
| `plugin logs NAME [-n N]` | — | the last N lines (default 40) of `~/.kitchen/logs/plugins/NAME.log`; no app needed |
| `plugin timers` | `plugin.timers` | plugin timers (`kitchen.every`): interval, runs, last fired, next due, last error and stats |
| `viewer open [PATH] [--line N] [--diff] [-t T]` | `viewer.open` | Select the tab. Omit the path for the file picker. End a folder path with `/`. |
| `viewer open-pr LINK [-t T]` | `viewer.open_pr` | Hand a link to an installed handler. The GitHub plugin accepts URLs and `owner/repo#N` for the tab's repository. |
| `decor set PATH --ns NS --items JSON\|FILE\|- [--kind K] [--version V] [--host H] [--worktree W]` | `decor.set` | replace namespace `ext.NS`'s diagnostics (or `--kind highlights`) for a file; `--version` hides them once the file changes |
| `decor clear [PATH] --ns NS [--kind K] [--host H] [--worktree W]` | `decor.clear` | for one file, or everywhere |

### Plans, agents and notifications

| Command | API method | Notes |
|---|---|---|
| `plan path [-t T]` | `plan.path` | Print the tab's target plan path. |
| `plan open [-t T]` | `plan.open` | Select the tab and open its plan reviewer. |
| `plan ready [-t T]` | `plan.ready` | Refresh the reviewer and notify the user. |
| `plan comments [--all] [-t T]` | `plan.comments` | open (and sent) comments; `--all` includes resolved |
| `plan resolve ID` | `plan.resolve` | Mark one comment ID as addressed. This does not approve the plan. |
| `agent state working\|idle\|needs-you` | `tab.agent_state` | the caller tab's agent state; idle and needs-you raise "agent finished" / "agent needs you" |
| `agent session ID` | `tab.agent_session` | the caller tab's agent session, which a revived tab resumes |
| `harness list` | `harness.list` | the harnesses ([harnesses.md](harnesses.md)); `*` marks the default; `installed` reports host detection (null while pending). `harness use auto` resets the choice |
| `harness use NAME` | `harness.use` | make new tabs run NAME, as the ⌘⇧P command does; saved as `default_harness` in `~/.kitchen/settings.toml` |
| `notify --title T [--body B] [-t T]` | `notify` | badge + macOS banner; harness hooks report `agent state` instead |
| `notifications [--unread] [--limit N]` | `notification.list` | Show recent notifications. The default limit is 50. |

### Slack and debugging

| Command | API method | Notes |
|---|---|---|
| `slack read-thread URL` | `slack.read_thread` | [Optional Perplexity integration](integrations.md#perplexity-slack-helpers). Use `--json` to check `complete`. |
| `slack dm-self` | `slack.dm_self` | Read the draft from stdin. Return the confirmed self-DM permalink. No recipient argument. |
| `debug screenshot PATH` | `debug.screenshot` | PNG of the window (works for a hidden kitchen too, see [testing.md](testing.md)) |
| `debug keys KEYS` | `debug.keys` | type into the focused pane: `gd`, `<cmd-p>main<cr>` |

### Tab creation and targeting

```text
kitchenctl tab new [--title TITLE] [--workspace W] [--no-focus]
  [--branch BRANCH | --main-checkout]
  [--task TEXT | --task-file FILE | --prompt TEXT | --prompt-file FILE]
  [--harness NAME | --command COMMAND | --no-agent]
```

- `--title` sets the tab name. `--task` requests a plan first. `--prompt` sends the message directly.
- `--harness NAME` chooses a specific agent only for this tab. Use `harness use auto` to restore automatic selection globally.
- A successful `tab new --json` returns `id`, `workspace`, `title`, `worktree`, `branch`, `tmux_session` and `plan_file`. `branch` can be null.
- `--branch` can reuse an existing tab and session. It does not send another initial prompt to that agent. Use `tab read-screen` before `tab send`.
- `--prompt` and `--task` require an agent. Choose one message option. File forms read a local path or `-` for stdin. `--no-focus` keeps the current selection.
- `--command` types a command into the shell instead of starting an agent. `--no-agent` starts a shell. Neither accepts an initial agent message.
- `--read` aliases `--main-checkout`. It shares files and allows edits. It conflicts with `--branch`.
- Outside a Kitchen tab, pass `--host` and `--worktree` for file-specific `decor` commands. `decor clear --ns NAME` without a path clears that namespace across files.
- `debug screenshot` writes to the Mac. `debug keys` works only from the Mac. Use [an isolated app](testing.md) for automated input.

### Internal helpers

Kitchen runs `__relay`, `harness start` and `harness ask` for the [agent adapters](harnesses.md).
Claude Code Stop hooks pass JSON on stdin to `__agent-stopped` and `__agent-session`.
`__claude-session` and `__opencode-session` find the worktree's session for inline questions.
`__opencode-answer` reads the JSON stream from `opencode run`.

## Agent state from a harness

Hooks run inside the tab and report `working`, `idle` or `needs-you` with `kitchenctl agent state STATE`.
Report `idle` once per completed turn. Kitchen handles notifications. Report the session ID with `kitchenctl agent session ID` for recovery.

When hooks miss a transition, Kitchen also watches terminal output. The quiet threshold is 20 seconds for Claude Code and 200 seconds for OpenCode.
Repeated output can change an idle or unreported tab to `working`. Kitchen ignores output immediately after user input.
The watcher does not change `needs-you`. See the [Claude hooks](../harnesses/claude/settings.json) and [OpenCode adapter](../harnesses/opencode/plugin/index.ts).

## Building for SSH hosts

Use `scripts/install.sh --linux` to include x86-64 and ARM64 Linux CLIs in the installed app.
For development, `scripts/build-cli-linux.sh` builds the static musl binaries with `cargo zigbuild`.
A packaged Mac-only app does not search the source checkout for them.

Workspace setup uploads the matching CLI to `~/.kitchen/bin/kitchenctl` on the SSH host.
It skips the upload when the saved hash matches and the executable passes `--version`.
Installation links `~/.local/bin/kitchenctl` unless a real file occupies that path. See [SSH setup](getting-started.md#remote-workspaces).
