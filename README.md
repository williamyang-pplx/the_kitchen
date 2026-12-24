# the kitchen

A macOS workspace manager for parallel terminal and coding-agent sessions.
Each tab can use its own Git worktree. Written in Rust (eframe/egui + alacritty_terminal).

## Start here

Install recent Rust, Apple's command-line tools, Git and tmux. A repository
without a first commit needs Git 2.42 or newer for an isolated edit tab.

```sh
scripts/install.sh              # build the Mac app and CLI, then launch
# In a Git checkout, if ~/.local/bin is on PATH:
kitchenctl workspace new --repo .
kitchenctl tab new --no-agent
```

Or press **⌘N** to open a checkout, **⌘T** for a new worktree or **⌘I** to
work in the selected checkout. Both can run a shell. Press **⌘.** to see
changes and **⌘/** for shortcuts. Closing a tab keeps its branch and files.

No config file, plugin, GitHub account or AI subscription is required. If
installed, Claude Code or OpenCode can run in a tab. Configure the agent on
that host first. `kitchenctl harness list` shows which tools Kitchen detected.
See [settings and upgrades](docs/harnesses.md#settingstoml) before upgrading
an existing customized installation.

## Features

- **Workspaces** in a vertical sidebar. Each is a repo on this Mac or on a
  trusted Linux host (SSH alias). Remote workspaces require a build with `--linux`.
  Drag workspaces to reorder them;
  right-click → Pin to top keeps one above the rest, and → Move to services
  puts a devbox that serves the kitchen (an inference gateway, say) in the
  Services section at the bottom (`kitchenctl workspace service -w W`).
- **Tabs**: new edit branches start at the last fetched `origin/<default>`
  (background fetch every five minutes and on ⌘T) or the local checkout if
  there is no remote base. With `--task`, the agent writes a plan you can
  comment on inline (⌘⇧I). Set `planning_skill` to use a custom skill. ⌘⇧A there asks the planning agent
  about the plan's lines.
- **PR review** (optional `github` plugin and authenticated `gh` on the Mac): paste a PR link (`https://github.com/<org>/<repo>/pull/<n>`,
  any suffix, or `<org>/<repo>#<n>`) into ⌘⇧P and the tab's viewer shows that
  PR's diff against its base (as on GitHub), checked out beside the repo in
  `<repo>-kitchen-pr-<n>`. Each PR viewed gets a ⌘⇧P entry (`github.pr_<n>`);
  `github.own_changes` goes back to the tab's own changes.
- **A tab's PRs** (optional `github` plugin): the tab's agent lists the PRs it opened in
  `.kitchen/tabs/<tab>/prs` (`$KITCHEN_PRS_FILE`, one number or link per
  line). ⌥S (or ⌘S) shows them in a menu, one section per stack, then the PRs opened
  here with ⌘⇧P, then the tab's own worktree; j/k and Enter show one. A PR
  in a merge queue has GitHub's yellow merge-queue icon.
  The menu's PRs are checked out and loaded in the background, one at a
  time, so switching to one is instant, and every viewer the tab showed is
  kept (cursor, folds and open file as you left them). When GitHub reports
  a new head for a PR, it is checked out and its viewer rebuilt behind the
  one on screen. While a PR not loaded yet is checked out, the viewer shows
  a frying pan tossing an egg.
- File viewer. With changes (a PR, or a tab after the agent's
  edits, followed live) ⌘. opens straight on the first changed file's diff,
  next to a tree of just the changed files (on a PR, one with unresolved
  review comments has a comment bubble, with their number from 2 on): j/k in the tree, or ⌥J/⌥K and
  `]c`/`[c` in the code, step through them; `a` in the list switches to the
  whole repo, ⌘B hides the list. On a PR the list starts with its
  reviewers, the checks blocking its merge (first, while it is in a merge
  queue, its place there), its labels, then a Description
  row that shows the PR's description rendered and, right below it, a
  Comments row (⌥K from the first changed file) that shows its thread
  (comments and review summaries): one entry per row, newest first, opened
  at the top and re-read every 15 s while shown. j/k step through the entries, Enter
  (zo / zc, zR / zM) shows or clips a long one. ⌘M there opens a box atop the page, above the newest entry; ⌘Enter posts it
  to the thread. `\ap`, `\aa` and `\au` fill the box with `atlantis plan`,
  `atlantis apply` or `atlantis unlock` without posting, and the box suggests
  each project's command from Atlantis's latest comments (⌃Space shows or
  hides the list, ↑/↓ move, Tab or Enter fills in). Comments are drawn as
  GitHub's cards in the kitchen's colors and in Menlo: profile pictures,
  author / role / bot / Atlantis-status labels, reviews as badges on a
  timeline, inline threads as one card each (Outdated / Resolved ones start
  collapsed: a click, Enter or zo opens one, zc closes it), and
  reactions as pills (their emoji); a comment's smiley or a pill adds or
  removes your reaction. The comment or ⌘⇧A answer under the cursor line is
  outlined, with its keys on it (j / k step between several on one line):
  `x` resolves a review thread (it collapses at once) or closes an answer,
  `J` / `K` scroll an answer, `u` unresolves the thread, and `yy` copies its GitHub link (on the
  Comments page, the entry's); the plan reviewer's answers close with `x`
  too. ⌘⇧L adds or removes a
  label: the PR's own come first, checked, then `favorite_labels` (run-ci),
  then the repo's others A–Z. Its
  review comments show under their lines, and ⌘M … ⌘Enter posts a comment (or a reply, on a
  commented line) to the PR on GitHub. Comments and ⌘⇧A answers render as
  Markdown, as GitHub renders them (GitHub's renderer and CSS, laid out by
  WebKit). ⌘⇧A asks the tab's agent about the cursor
  line or selection: the question goes to a fork of its session (for Claude
  Code, `claude -p --resume <id> --fork-session` on the tab's host), so the
  answer has the agent's context, model and tools, and the agent never sees
  it. It may not edit files. Tabs without a session ask the default harness's
  `ask_model` (sonnet, see [docs/harnesses.md](docs/harnesses.md)). Enter
  sends the question and the answer shows under the line in a box that shows
  the newest turn and scrolls (wheel, or `J` / `K`) to the earlier ones, with
  a follow-up field under it after each answer (when the cursor is still
  there) that asks in the same thread; Claude Code's forks are kept in `~/.claude/projects/-kitchen-asks/`. Esc in the
  field closes it and ⌘⇧A on the asked lines opens it again; Esc on them
  closes the thread. Tabs without changes open on a folder view
  (the repository root unless you set `viewer_default_dirs`). Vim
  navigation (`-` up a folder, Enter opens), an fzf-style ⌘P file finder (in the viewer)
  (space-separated terms, smart case), diff/plain mode, jump-to-definition and an
  local outline mode. Set `summary_model` to send source to Claude Code on the Mac for summaries.
- **Plugins** (neovim-style Lua in `~/.kitchen/plugins/`): commands, keys,
  viewer diagnostics/highlights, `gd`/`gr` providers, and jobs or
  long-running processes (language servers) on the tab's devbox. ⌘⇧P is the
  command palette. The plugin folder starts empty. [Install one example or write your own](docs/plugins.md).
- **Dashboard** (⌘D, or the grid at the right end of the tab strip): each
  plugin timer's runs (last fired, next due, stats), and the workspace's
  worktrees, disk and RAM on its host, from the `dashboard` plugin.
- **`kitchenctl`**: the public CLI, so agents can do everything you do from
  the keyboard. See [docs/cli.md](docs/cli.md) or run `kitchenctl guide`.

## Build and run

```bash
scripts/install.sh              # ~/Applications/The Kitchen.app and ~/.local/bin/kitchenctl
scripts/install.sh --linux      # include Linux x86-64 and ARM64 CLIs (cargo-zigbuild + Zig)
scripts/install.sh --no-linux   # Mac only, even on an upgrade from a Linux-enabled bundle
scripts/install.sh --no-restart # package without quitting or opening the app
cargo build -p kitchen-app -p kitchenctl  # development; run target/debug/kitchen-app
scripts/build-cli-linux.sh      # just the devbox binaries (needs cargo-zigbuild + zig)
scripts/screenshots.sh [DIR]    # PNGs of every view, from a hidden, isolated test kitchen
```

Upgrades rebuild Linux support when the previous bundle contains it. Use SSH
only with trusted machines: the remote `kitchenctl` relay can control the Mac
app. Configure noninteractive SSH first, then run `kitchenctl workspace new
--host my-server --repo '~/project'`. Each host needs Git and tmux. If setup
fails, use `kitchenctl workspace bootstrap` after fixing the reported error.

To choose a specific agent, use the
⌘⇧P command "harness: open new tabs with …" or `kitchenctl harness use
opencode`, which saves `default_harness` in `~/.kitchen/settings.toml`
([docs/harnesses.md](docs/harnesses.md)). State is
in `~/.kitchen` (`KITCHEN_STATE_DIR` overrides it for an isolated test
kitchen; `KITCHEN_HIDDEN=1` keeps a test kitchen off the screen, see
[docs/testing.md](docs/testing.md)). Tabs are tmux sessions on the kitchen's own server:
`tmux -L kitchen ls`. When a host restarts (a devbox resumed from pause),
a tab's session comes back in its worktree with its agent resuming the
conversation it was in.

### Optional Perplexity Slack integration

Both commands below require `dotfiles_local` to point to the Mac checkout
containing the helper modules. They are disabled on fresh installs.

#### Read a Slack thread

Run `kitchenctl slack read-thread '<permalink>' --json` with a Perplexity Slack
message or reply link. Claude Code on the Mac calls the official Slack plugin.
The result contains `channel_id`, `message_ts`, the original text blocks in
`content`, and `complete` (false for partial results, null when unknown).

Install the `read-slack-thread` skill from dotfiles and sign in to the official
Slack plugin in Claude Code on the Mac. Set `slack_read_enabled = true` at the
top level of `~/.kitchen/settings.toml` on the Mac and restart the Kitchen.
This enables the Mac socket and every devbox socket with an open Kitchen
workspace, including future workspaces. Closing the last workspace on a
devbox stops new reads from it. The relay sends the result, not credentials.

#### Send a Slack draft to yourself

Pipe the draft to `kitchenctl slack dm-self --json`. The command accepts only
message text on stdin and returns the DM `permalink` on confirmation.

Update the Kitchen app and `kitchenctl` on the Mac and devboxes first. Install
`draft-slack-pr` from dotfiles on the Mac and sign in to Claude Code’s Slack
plugin. Copy your member ID from your Slack profile. Set
`slack_self_user_id = "<your member ID>"` at the top of the Mac’s
`~/.kitchen/settings.toml` and restart Kitchen. This enables self-DMs from the
Mac and devboxes with an open workspace. The signed-in user must match the ID.
Omit the setting to disable sends. `slack_read_enabled` controls reads only.

### Agent guide

Every agent the kitchen starts gets the `kitchenctl` guide in its context
(Claude Code: a SessionStart hook runs `kitchenctl guide`, on this mac and on
devboxes), so nothing needs installing.

## Keybindings

Every key can be changed in `~/.kitchen/keybindings.toml`. The defaults are in
[`crates/kitchen-app/assets/keybindings.toml`](crates/kitchen-app/assets/keybindings.toml);
your file lists only what you change, and reloads within a second. A line
replaces all of an action's default keys (`quit = ["cmd+shift+q"]`), and `[]`
unbinds it.

Sections are places in the kitchen (global, terminal, panel, viewer, vim,
file list, plan, picker, menu, dialog, input, edit, plugins). A key bound in
an inner place wins over the same key outside it, so `cmd+d` is the diff in
the viewer and the dashboard elsewhere. A mistake shows a toast and keeps the
last good keymap. ⌘/ shows the live list, and every key hint in the window
reads it too.

A tab shows either its terminal or its side panel (the file viewer or the
plan) on the whole screen; ⌘. switches between the terminal and the viewer,
and each tab remembers which one it was showing when you come back to it.
By default, app shortcuts are ⌘+key and act on what is shown: tab keys (⌘T ⌘I ⌘W)
only in the terminal, panel keys (⌘M ⌘O ⌘Enter) only in the viewer or plan;
the rest are global (⌘D: diff in the viewer or plan, the dashboard elsewhere). Terminals get all other keys; the viewer uses vim
keys (`gd` definition, `gr` references, `Ctrl-o` back, `]d` next diagnostic, …).
`gd`/`gr` ask a plugin's language server when there is one (Python: ty) and
search text when it has nothing: a name bound in the same function or file
jumps straight there, other text matches open a list.
In a terminal, ⌘-click opens the file path or URL under the pointer; ⌘V with
an image on the clipboard (or dropping files on it) pastes the files' paths,
which Claude Code attaches (on a devbox the files are first copied to
`~/.kitchen/attachments` there).

Plugin keys (`kitchen.keymap`) are defaults too: `[plugins]` in your file
replaces them, e.g. `"github.open_in_browser" = ["cmd+shift+o"]`.

## Layout

| path | what |
|---|---|
| `crates/kitchen-app` | the GUI and the socket API server |
| `crates/kitchenctl` | the CLI (also the devbox relay) |
| `crates/kitchen-core` | hosts (local/ssh), git worktrees, tmux, SQLite, bootstrap |
| `crates/kitchen-harness`, `harnesses/` | tab agents: each harness's folder, embedded in kitchenctl |
| `crates/kitchen-proto` | wire types shared by app and CLI |
| `crates/kitchen-symbols` | symbol extraction for the viewer |
| `docs/cli.md` | CLI and API reference |
| `docs/harnesses.md` | tab agents: adding a harness; `settings.toml` |
| `docs/plugins.md` | plugins: the bundled ones, the Lua API, design notes |
| `docs/testing.md` | running a hidden test kitchen |

## Threads

`Engine` (Arc, short locks) is shared by the UI thread, API connection threads and
background jobs. Slow work never holds a lock. The UI owns terminals and panel state;
the engine asks it to do UI things through `UiCommand`s.
