# kitchenctl reference

`kitchenctl` controls the kitchen from a shell. It is the public interface
for agents: anything the user does with the keyboard, an agent can do here.
Every command has `--help` with examples; `kitchenctl guide` prints the agent
guide.

## Transport

- Newline-delimited JSON over a unix socket: one `Request`
  (`{"id", "method", "params", "caller"}`) per line, one `Response`
  (`{"id", "ok", "result" | "error"}`) per line. Types: `crates/kitchen-proto`.
- Socket: `$KITCHEN_SOCKET_PATH`, else `~/.kitchen/kitchen.sock`
  (`--socket PATH` overrides both). `KITCHEN_STATE_DIR` moves all of `~/.kitchen`.
- **On a devbox** the socket belongs to `kitchenctl __relay`, which the app runs
  over ssh (the devbox gateway blocks ssh port/socket forwarding). The relay
  wraps each request line in `{"rid", "line"}` frames on its stdout; the app
  answers on its stdin. The relay exits and removes its socket when ssh drops;
  the app restarts it with backoff (2s up to 60s). The relay also pings the app
  every 10 s (`system.ping`): a sleeping mac leaves ssh half-open, so with no
  answer for 20 s it answers waiting clients with an error, removes its socket
  and exits.
- **Offline mode.** When the socket can't be connected to, `tab.list`,
  `tab.send`, `tab.send_key` and `tab.read_screen` run without the app.
  kitchenctl reads the host's tab mirror, `tabs.json` beside the socket (so
  `--socket` moves it too), which the app writes on tab and workspace changes,
  at launch and when a devbox relay connects. It resolves the handle with the
  app's rules (`kitchen_proto::resolve`), runs `tmux -L kitchen` on its host and
  prints a note on stderr. Only tabs on that host can be reached. A request
  that was sent but got no answer is never retried offline.
- `caller` is filled from `KITCHEN_WORKSPACE_ID` / `KITCHEN_TAB_ID`, so
  commands default to the tab they run in.

## Handles

Workspaces: id, `workspace:N` or `N` (1-based sidebar order), or name.
Tabs: id, `tab:N` or `N` (1-based within the workspace), title, or tmux
session name. Without a handle: the caller's workspace/tab, then the one
selected in the window. Offline, nothing is selected: pass `--tab` (or
`--workspace` for `tab list`) or run inside the tab.

## Output and exit status

Default output is short text; `--json` (anywhere on the line) prints the raw
result. Exit codes: `0` ok, `1` the app refused (message on stderr; with
`--json` also `{"ok": false, "error"}` on stdout), `2` usage error, `3` the
app is not reachable and offline mode, where it applies, could not serve the
request (the message says why; `--json` prints nothing on stdout then).

## Commands

| command | API method | notes |
|---|---|---|
| `ping` | `system.ping` | |
| `identify` | `system.identify` | caller workspace/tab, worktree, branch, plan file; focused ids |
| `guide` | — | agent guide markdown; `--json` → `{topic, format, content}` |
| `rpc <method> [json]` | any | raw call |
| `workspace list` / `ls` | `workspace.list` | workspaces with tabs |
| `workspace current` | `workspace.current` | |
| `workspace new --repo P [--host H] [--name N] [--service]` | `workspace.create` | `--host` = `local` or an ssh alias; bootstraps the host in the background; `--service` lists it under Services |
| `workspace select W` / `next` / `prev` | `workspace.select` / `.next` / `.prev` | ⌘J / ⌘K |
| `workspace rename NAME [-w W]` | `workspace.rename` | |
| `workspace service [-w W] [--off]` | `workspace.set_service` | move a workspace into Services, the sidebar's bottom section for devboxes that serve the kitchen; `--off` moves it back |
| `workspace close W` | `workspace.close` | ends tmux sessions; repo + worktrees stay |
| `workspace read [-w W \| --all]` | `workspace.mark_read` | clears the yellow unread dots; marks the tabs' notifications read |
| `workspace bootstrap [-w W]` | `workspace.bootstrap` | refresh tool detection and optional dotfiles; install kitchenctl and start the SSH relay on remote hosts |
| `tab list [-w W]` | `tab.list` | with each tab's agent state |
| `tab new [--task T\|--task-file F\|--prompt T\|--prompt-file F] [--branch B\|--read] [--title T] [--command C] [--no-agent] [--harness H] [--no-focus] [-w W]` | `tab.create` | new worktree from the remote default or local HEAD; `--branch` reuses an existing checkout; `--read` shares the workspace checkout. `--task` starts planning, `--prompt` passes a message directly. Both need an agent. A receipt confirms tab creation; check `tab read-screen` for agent startup errors |
| `tab select T [-w W]` | `tab.select` | ⌘1…⌘8, ⌘9 last tab |
| `tab rename TITLE [-t T]` | `tab.rename` | |
| `tab close [-t T]` | `tab.close` | ends the tmux session; worktree stays |
| `tab send TEXT [--enter] [-t T]` | `tab.send` | `-` reads stdin; multi-line text is pasted as one bracketed paste |
| `tab send-key KEY… [-t T]` | `tab.send_key` | tmux key names: `Enter`, `Escape`, `C-c`, `Up` |
| `tab read-screen [--scrollback N] [-t T]` | `tab.read_screen` | |
| `worktree list [--status] [-w W]` | `worktree.list` | role (main/edit/spare), branch, owning tab, whether a viewer uses it (an open PR in a tab's ⌥S menu, or on screen), dirty with `--status` |
| `worktree remove PATH [--force] [-w W]` | `worktree.remove` | refuses the main checkout, worktrees an open tab uses, and dirty ones without `--force` |
| `plugin list` / `ls` | `plugin.list` | plugins, their status and commands |
| `plugin reload [NAME]` | `plugin.reload` | one plugin, or all; plugins also reload when their files change |
| `plugin run COMMAND [-t T]` | `plugin.run` | a plugin command, e.g. `ruff.explain` |
| `plugin logs NAME [-n N]` | — | the last N lines (default 40) of `~/.kitchen/logs/plugins/NAME.log`; no app needed |
| `plugin timers` | `plugin.timers` | plugin timers (`kitchen.every`): interval, runs, last fired, next due, last error and stats |
| `viewer open [PATH] [--line N] [--diff] [-t T]` | `viewer.open` | |
| `viewer open-pr LINK [-t T]` | `viewer.open_pr` | requires a link handler such as the optional GitHub plugin; loads a PR (URL or `owner/repo#N`) into the tab's viewer, as pasting it into ⌘⇧P does; the PR must be in the tab's repo |
| `decor set PATH --ns NS --items JSON\|- [--kind K] [--version V] [--host H] [--worktree W]` | `decor.set` | replace namespace `ext.NS`'s diagnostics (or `--kind highlights`) for a file; `--version` hides them once the file changes |
| `decor clear [PATH] --ns NS [--kind K] [--host H] [--worktree W]` | `decor.clear` | for one file, or everywhere |
| `plan path` / `open` / `ready` | `plan.path` / `.open` / `.ready` | `ready` reloads the reviewer and notifies the user |
| `plan comments [--all]` | `plan.comments` | open (and sent) comments; `--all` includes resolved |
| `plan resolve ID` | `plan.resolve` | |
| `agent state working\|idle\|needs-you` | `tab.agent_state` | the caller tab's agent state; idle and needs-you raise "agent finished" / "agent needs you" |
| `agent session ID` | `tab.agent_session` | the caller tab's agent session, which a revived tab resumes |
| `harness list` | `harness.list` | the harnesses ([harnesses.md](harnesses.md)); `*` marks the default; `installed` reports host detection (null while pending). `harness use auto` resets the choice |
| `harness use NAME` | `harness.use` | make new tabs run NAME, as the ⌘⇧P command does; saved as `default_harness` in `~/.kitchen/settings.toml` |
| `notify --title T [--body B] [-t T]` | `notify` | badge + macOS banner; harness hooks report `agent state` instead |
| `notifications [--unread] [--limit N]` | `notification.list` | |
| `debug screenshot PATH` | `debug.screenshot` | PNG of the window (works for a hidden kitchen too, see [testing.md](testing.md)) |
| `debug keys KEYS` | `debug.keys` | type into the focused pane: `gd`, `<cmd-p>main<cr>` |

Hidden helpers: `__relay` (devbox tunnel, above); `harness start|ask`,
which run a tab's harness on its host ([harnesses.md](harnesses.md)); the
Claude Code Stop hooks `__agent-stopped` (reports the agent idle unless
background subagents are still running) and `__agent-session` (records the
session a revived tab resumes), which read the hook's JSON on stdin; and
`__claude-session` and `__opencode-session`, which find a worktree's
session for ⌘⇧A, and `__opencode-answer`, which reads `opencode run --format
json`.

## Agent state from a harness

A harness reports its state from hooks that run inside the tab:
`kitchenctl agent state working|idle|needs-you`. The kitchen draws the tab's
mark and raises the banners, so the harness does not call `notify`. Report
idle once per finished turn. The kitchen also watches each agent tab's
pane, because some changes fire no hook. A tab marked working that prints
nothing for 20 s becomes idle (an interrupt fires no Stop). An idle or
unreported tab that keeps printing becomes working (a turn started by a
message from another session or a finished background task fires no
UserPromptSubmit). Output right after your own typing, pasting or
scrolling in a tab doesn't count. A tab that needs you is left alone. Claude Code's wiring
is [`harnesses/claude/settings.json`](../harnesses/claude/settings.json); see
[harnesses.md](harnesses.md) for the rest of a harness.

## Building for devboxes

`scripts/build-cli-linux.sh` cross-builds static musl binaries with
`cargo zigbuild`. Workspace setup uploads the matching one to
`~/.kitchen/bin/kitchenctl` on the devbox (skipped when the hash matches) and
links `~/.local/bin/kitchenctl` to it.
