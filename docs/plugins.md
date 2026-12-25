# Kitchen plugins

Plugins add commands, shortcuts, viewer content and background jobs. The Lua runtime runs on the Mac.
A plugin can run programs on the Mac or on a workspace host. Install only plugins you trust.
See [repository plugins](#repository-plugins), [the Lua API](#api-level-21) or [design notes](#design-notes).

## Quick start

A fresh install has no plugins. To try Markdown preview, run these commands from the Kitchen source directory on the Mac.
If `~/.kitchen/plugins/markdown` already exists, skip the copy.

```sh
mkdir -p ~/.kitchen/plugins
cp -R plugins/markdown ~/.kitchen/plugins/
kitchenctl plugin reload markdown
kitchenctl plugin list
```

Open a Markdown file in the viewer. Press **⌘⇧V** to switch between source and preview.
A copy stays independent of the source checkout. A symlink receives changes from its target and requires that directory to stay in place.

### Write your first command

Create `~/.kitchen/plugins/hello/` on the Mac. The directory name supplies the command prefix.
Save this file as `plugin.toml`:

```toml
name = "hello"
description = "says hi"
api = 21
filetypes = []          # [] accepts file events for all extensions
[config]
greeting = "hi"
```

Save this file as `init.lua` in the same directory:

```lua
kitchen.command("greet", function(ctx)
  local where = ctx.viewer and ctx.viewer.path or ctx.worktree or "Kitchen"
  local message = kitchen.config.greeting .. " from " .. where
  print(message)
  kitchen.notify(message)
end, { desc = "say hi" })
kitchen.keymap("cmd+shift+u", "hello.greet")        -- anywhere
kitchen.keymap("viewer", "<leader>g", "hello.greet") -- viewer normal mode: <leader>g
```

From a terminal on the Mac, run:

```sh
kitchenctl plugin reload hello
kitchenctl plugin list
kitchenctl plugin run hello.greet
kitchenctl plugin logs hello
```

Look for `hello.greet` in **⌘⇧P** and a message in the status bar.
`print()` and errors go to `~/.kitchen/logs/plugins/hello.log`. The command runs asynchronously.
Kitchen watches `plugin.toml` and Lua files. To uninstall a plugin, move its directory or symlink out of `~/.kitchen/plugins/`.

## Repository plugins

Install individual plugins with the quick start above. `scripts/install.sh --with-plugins` links the entire collection into `~/.kitchen/plugins/`.
It preserves existing entries and skips names with a `.skip-<name>` file in that directory.
A normal upgrade keeps existing links. The full collection includes automatic cleanup and login synchronization.

| Plugin | What it does |
|---|---|
| [markdown](../plugins/markdown/plugin.toml) | Adds Markdown preview on **⌘⇧V**. |
| [todo](../plugins/todo/plugin.toml) | Highlights markers such as `TODO` and `FIXME`. |
| [ruff](../plugins/ruff/plugin.toml) | Runs Ruff on the file host for Python diagnostics. |
| [python](../plugins/python/plugin.toml) | Provides Python definitions and references through a language server. The default is ty. `build_venv` can run `uv sync`. |
| [github](integrations.md#github-review) | Adds PR review, labels, conversations and review comments. Requires `gh` on the Mac. |
| [dashboard](../plugins/dashboard/plugin.toml) | Shows worktree counts, disk space and memory on **⌘D**. |
| [download](../plugins/download/plugin.toml) | Run `kitchenctl plugin run download.pull` in a remote tab. It moves files from `~/outbox/` to `~/Downloads/devbox/<host>/` on the Mac with rsync. |
| [prune-worktrees](../plugins/prune-worktrees/plugin.toml) | Force-removes eligible idle worktrees, including uncommitted changes. The default idle period is six hours. This can affect worktrees created outside Kitchen. |
| [bazel-cache](../plugins/bazel-cache/plugin.toml) | Removes unused output bases and evicts cache entries under `~/bazel-cache` according to disk and size limits. |
| [mcp-token-sync](../plugins/mcp-token-sync/plugin.toml) | Copies configured MCP access tokens to each SSH host with an open workspace. The server list starts empty. |
| [cli-token-sync](../plugins/cli-token-sync/plugin.toml) | Refreshes Shipyard, Buildkite and Serval logins on the Mac. Copies access tokens to all open SSH hosts every five minutes. |
| [llm-gateway](../plugins/llm-gateway/plugin.toml) | Uses the Perplexity devbox CLI to resume Services hosts, maintain gateway forwards and copy the gateway token. |
| [teammates](../plugins/teammates/PROTOCOL.md) | Connects selected workspaces to a broker. Requires `broker_url` and a workspace list. |
| [computer-dispatch](../plugins/computer-dispatch/README.md) | Starts tabs from a private Computer Project. Requires a project, owner and workspace list. |

The sync plugins leave refresh tokens on the Mac. They also check for new hosts every ten seconds after startup.
The gateway plugin can resume a manually paused devbox. To keep it paused, remove all its workspaces from Services first.
Use `kitchenctl workspace service --workspace NAME --off` for each workspace.

## Configuration

In `~/.kitchen/plugins.toml` on the Mac, use a section named after the plugin directory.
Each entry overrides a manifest `[config]` key. `enabled = false` disables the plugin.
After you change this file, run `kitchenctl plugin reload NAME` on the Mac. For example, reload `hello` to change its greeting:

```toml
[hello]
greeting = "Welcome"

[ruff]
select = "B,UP"
[todo]
enabled = false
```

## API (level 21)

A manifest's `api = N` is the level it needs: a kitchen with a lower level
refuses the plugin (logged).
Besides `kitchen.lint` and `kitchen.lsp` (below), `require("kitchen.util")`
has the helpers the repository plugins share (`q` shell quoting, `shell_path`,
`human`, `basename`, `sh`, `why`, `why_with_stdout`, `hosts`, `warner` for
warnings that stand across timer runs, `in_dark_wake`, `push_hosts`, and
`schedule` / `sync_schedule` for a `pass` timer with a `run` command); see
`crates/kitchen-app/src/plugins/util.lua`.

### Events

```lua
kitchen.on("file_opened", function(ev) end)   -- the viewer loaded a file
kitchen.on("file_changed", function(ev) end)  -- …and it changed on disk since
kitchen.on("stop", function() end)            -- before a reload or stop kills its processes
kitchen.on("open", function(ev) end)          -- a link typed into ⌘⇧P (see Views)
kitchen.on("views", function(ev) end)         -- the tab requests its view menu (see Views)
kitchen.on("comment", function(ev) end)       -- ⌘M … ⌘Enter in the viewer (see Comments)
kitchen.on("dashboard", function(ev) end)     -- a dashboard was shown / hidden (see Dashboard)
kitchen.on("conversation", function(ev) end)  -- a PR's description or comments was shown / hidden (see Conversation)
kitchen.on("react", function(ev) end)         -- a reaction picked on a comment card (see Cards)
kitchen.on("resolve", function(ev) end)       -- x / u on a highlighted review thread (see Comments)
```

For `file_opened` and `file_changed`, `ev.file` contains `host`, `worktree`, `path` and `abs`.
Pass `ev.file` to `kitchen.diagnostics.set`. `ev.filetype` is the extension and `ev.version` is the content hash.
`ev.text()` returns the file contents or `nil` above 2 MiB. The manifest's `filetypes` filter applies to file events.
After a reload, Kitchen replays up to 64 recent files with `ev.replay = true`. The cached text can differ from disk.

### Commands and keys

```lua
local target = kitchen.command("show", function(ctx)
  if ctx.viewer and ctx.viewer.path then kitchen.notify(ctx.viewer.path) end
end, { desc = "Show the viewer path", remote = false })
kitchen.keymap("cmd+shift+e", target, { when = "viewer" })
kitchen.keymap("viewer", "<leader>xy", target)   -- <leader> then 1–3 keys, viewer normal mode
```

`target` is a command name. A CLI call does not supply `ctx.viewer`.
Without an active tab, other context fields can also be absent. Check them before use.
`ctx = {workspace, tab, host, worktree, viewer =
{path, file, worktree, line, col, menu}}`: `file` is `{host, worktree, path,
abs}` like `ev.file`, `worktree` the one the viewer shows (a PR's, after
`kitchen.view`), and `col` the 1-based character of the raw line where the
identifier under (or right after) the cursor starts. While the ⌥S menu is up (a plugin chord still fires then), `menu` is
the `{label, section, url}` of the `kitchen.views` entry under its cursor, `{}`
on the tab's worktree row.
Chords need cmd, alt or ctrl. `when`: `any` (default) or `viewer`;
ctrl-only chords need `viewer` (terminals keep them). `remote = true` lets
`kitchenctl plugin run` from a devbox run the command.

`kitchen.keymap` sets a command's *default* keys. `[plugins]` in
`~/.kitchen/keybindings.toml` replaces them (`"ruff.explain" = ["<leader>x"]`)
in the places the plugin registered the command (chords: its `when`; leader
maps: the viewer). `<leader>` is `leader` in that file (`\` by default). A
default may not take a key a built-in binds where the chord applies, or an
`[edit]` key (the call errors); a keybindings.toml reload that makes one
collide drops it with the same error. The defaults are in
`crates/kitchen-app/assets/keybindings.toml`.

### Pickers

```lua
kitchen.pick({ title = "Labels · #12", items = {
  { label = "run-ci", detail = "Override the deep-stack CI skip", checked = true, color = "#0e8a16" },
  { label = "bug" },
} }, function(i) end)   -- i: the chosen item (1-based), nil on Esc
```

Shows a fuzzy picker where the ⌘⇧P palette goes. Another pick, or ⌘⇧P,
closes it, and its `cb` gets nil; `cb` runs once, unless the plugin reloads
first (then a choice is a toast). `detail` is dimmed on the right,
`checked` draws a check before the label, `color` (`#rrggbb`) a swatch.
Items keep their order until the user types. See `github.labels` (⌘⇧L) in
`plugins/github/init.lua`.

### Diagnostics and highlights

```lua
kitchen.diagnostics.set(ev.file, {
  { line = 3, col = 5, end_col = 9, severity = "error", message = "…", code = "F401" },
}, { version = ev.version })
kitchen.diagnostics.clear(file_or_nil)
kitchen.highlights.set(ev.file, { { line = 1, col = 1, end_col = 5, group = "keyword" } }, { version = ev.version })
kitchen.highlights.clear(file_or_nil)
```

* Lines 1-based; columns 1-based **characters of the raw line** (a tab is one
  column), `end_col` exclusive; `end_line` optional.
* `severity`: `error`, `warning`, `info`, `hint` (or LSP numbers 1–4).
* `group`: a TextMate scope colored by the theme (`keyword`, `string`,
  `comment`, `entity.name.function`, `constant.numeric`, …), `error`/
  `warning`/`info`/`todo`, or `#rrggbb`.
* Each call replaces the plugin's previous set for that file (optionally per
  sub-namespace: `{ ns = "extra" }`). With `version`, the set hides itself
  once the file's text changes.
* The viewer shows a gutter sign, an underline, the first message after the
  line, and the full message on the status line. `]d` / `[d` jump between
  diagnostics; ⌘⇧P → "diagnostics in this file" lists them.

### Processes

```lua
kitchen.run({ cmd = {"ruff", "check", "-"}, host = ev.file.host, cwd = ev.file.worktree,
              stdin = ev.text(), timeout = 30 }, function(res) end)
local res = kitchen.run_sync({ sh = "git log -1 --format=%s", host = ctx.host, cwd = ctx.worktree })
-- res = {code, stdout, stderr, timed_out}
```

`host` defaults to `"local"`. Use `ev.file.host` or `ctx.host` for a workspace job.
Remote jobs use SSH. `sh = "…"` runs a shell script. Prefer `cmd` for separate arguments.
The default timeout is 30 seconds. A timeout kills the job. Results that arrive after a reload are
dropped. Non-interactive ssh shells have a minimal PATH — prefer
`sh = 'export PATH="$HOME/.local/bin:$PATH"; …'`.

### Long-running processes

```lua
local p = kitchen.spawn {
  sh = "exec my-server --stdio", host = ctx.host, cwd = root,   -- or cmd = {…}
  on_stdout = function(chunk) end,   -- raw bytes, as they arrive
  on_stderr = function(chunk) end,   -- dropped without one
  on_exit = function(code) end,
}
p:write(bytes)   p:close()   -- close stdin      p:kill()
```

No timeout; at most 8 per plugin. Reloading or stopping the plugin runs its
`stop` handlers, closes every process's stdin, waits up to 0.5 s, then kills
what is left; a local process goes with its process group (the server a
`uvx` wrapper started), on a devbox the ssh goes and the remote process sees
EOF on stdin.

### gd / gr providers

```lua
kitchen.provide("definition", function(ctx, reply)   -- or "references"
  reply({ { path = "pkg/a.py", line = 12, col = 5 } })  -- nil = "can't tell"
end, { filetypes = { "py" } })
```

The viewer asks the provider for the file's type on `gd` / `gr`. `reply`
may be called later (after a server answers). `path` is worktree-relative,
or absolute for files outside it; `col` is a raw 1-based character; an
optional `text` is the preview line (filled in when missing). `reply(nil)`,
an error, a definition that is the asked word itself, or no answer within
20 s makes the viewer use its text search; `reply({})` means "none". The
viewer waits for the provider (no text search runs meanwhile), drops an
answer that arrives after the user opened another file, moved to another
line or pressed Esc, and doesn't ask on a removed diff row. The text search only
looks at files of the same language. `gd` jumps straight to a name bound in
the same function or file (a Python scope walk); other matches open a list,
imported modules first, then the nearest folders.

### Language servers

```lua
local server = require("kitchen.lsp").define {
  name = "ty", filetypes = { "py", "pyi" }, language_id = "python",
  root_markers = { "pyproject.toml", "setup.py" },   -- or tiers, see below
  cmd = function(root) return "exec uvx ty server" end,   -- a sh script
  prepare = function(ctx, done) done { settings = {}, init_options = {} } end,
  settings = {},         -- workspace/configuration answers, by section
  max_rss_mb = 6144,     -- restart a server using more memory (0: no cap)
  idle_minutes = 15,     -- stop a server nobody used for that long (0: never)
}
```

A plugin defines one server. It starts one per (host, project root) — the
nearest directory with a marker, up to the worktree — when the viewer opens a
matching file, keeps open files in sync, and provides `definition` /
`references`. Markers can
come in tiers, `{ { "ty.toml", { file = "pyproject.toml", contains =
"[tool.ty" } }, { "pyproject.toml" } }`: each tier walks up to the worktree
and the first tier with a match wins, so a file that names the project beats
a nearer one that only names a package. `prepare(ctx, done)` runs once per
root (`ctx = {host, root, worktree}`) before its server starts; the
`settings` and `init_options` it passes to `done` are that root's. Files outside
the worktree (an installed package you jumped into) use the server that
last answered on that host.

A new `gd` (or `gr`) cancels the one still running (`$/cancelRequest`), and
requests older than 20 s are cancelled. Every 5 s the client checks each
server's memory (its whole process tree) and restarts it above
`max_rss_mb`, stops servers idle for `idle_minutes`, and keeps at most 3
per host (starting a fourth stops the least recently used). Every exit is
logged with its code; a server that dies within 30 s three times is not
restarted until the plugin reloads. On unload the client cancels requests
and sends `exit` before the process is killed.

Servers learn about files that change on disk without the viewer (an
agent's edit, a checkout, a rebase) from the client: it polls `git status`
(and HEAD) under each server's root and sends `didChangeWatchedFiles`,
every 5 s or, on a big repo where `git status` is slow, every ten times as
long as it takes. A changed `uv.lock`, `ty.toml` or root `pyproject.toml`,
or more than 2000 changed files, restarts the server instead. Replayed
files are not opened on the server (it reads them from disk), and at most
32 documents stay open per server. `lsp.restart(server, host, root)` stops
and restarts one, once it isn't answering a `gd` / `gr`. See `plugins/python/init.lua`.

### Linters

```lua
require("kitchen.lint").define {
  sh = function(ev)
    return "ruff check --output-format=json --stdin-filename " .. require("kitchen.util").q(ev.file.path) .. " -"
  end,
  parse = function(res)
    if res.code > 1 or res.timed_out then return nil end
    local items = {}
    for _, issue in ipairs(kitchen.json.decode(res.stdout)) do
      table.insert(items, { line = issue.location.row, col = issue.location.column,
                            message = issue.message, severity = "warning" })
    end
    return items
  end,
}
```

Runs on every `file_opened`/`file_changed` (the manifest's filetypes) on the
file's host, in its worktree, with the viewer's text on stdin; results for
superseded versions are dropped. See `plugins/ruff/init.lua`.

### Views

```lua
kitchen.on("open", function(ev)   -- command context plus `text`
  if not ev.tab or ev.text ~= "owner/repo#12" then return end
  kitchen.view {
    tab = ev.tab,
    rev = "refs/kitchen/pr/12",  -- checked out detached in <repo>-kitchen-pr-12 (no tab, no agent)
    name = "kitchen-pr-12",
    fetch = { "+refs/pull/12/head:refs/kitchen/pr/12" },  -- fetched from origin first
    base = "origin/main",        -- the viewer diffs against merge-base(HEAD, this)
    have = {                     -- optional: skip the fetch when these revs already name these commits
      { rev = "refs/kitchen/pr/12", commit = "<headRefOid>" },
      { rev = "refs/remotes/origin/main", commit = "<baseRefOid>" },
    },
  }
end)
kitchen.command("own_changes", function(ctx)
  if ctx.tab then kitchen.view { tab = ctx.tab } end
end)
```

A link (a URL or `owner/repo#N`) typed into ⌘⇧P goes to every plugin's
`open` handler; the one that recognises it calls `kitchen.view` (the rest
return). Fetch and checkout run in one round trip on the workspace host.
With `large_repo_optimizations = true`, a new checkout can reuse a spare. The viewer shows that worktree,
with `ctx.viewer.worktree` set to it. With `have` (the commits GitHub
reports for the PR's head and base), the fetch is skipped when they are
already there, so going back to a PR that hasn't moved costs no round trip
to GitHub. See
`plugins/github/init.lua`.

```lua
kitchen.on("views", function(ev)   -- ⌥S: the tab's command ctx, plus ev.prs (the lines
                                    -- of its $KITCHEN_PRS_FILE) and ev.branch (checked out, or nil)
  kitchen.views {
    tab = ev.tab,
    entries = {
      { section = "main ← feature/search", label = "#12 add retries", detail = "1/2", state = "merged",
        view = { rev = "refs/kitchen/pr/12", name = "kitchen-pr-12", fetch = { "+refs/pull/12/head:refs/kitchen/pr/12" }, base = "origin/main" } },
      { section = "main ← feature/search", label = "#13 use them", detail = "2/2 · live", state = "open", approved = true,
        reviewers = { { state = "waiting", name = "search", team = true, status = "requested", members = { "@alex", "@max" } },
                      { state = "done", name = "@al", status = "approved" } },
        gates = { { state = "failed", label = "atlantis/apply-gate", note = "…still need a confirmed successful apply." } },
        labels = { { name = "run-ci", color = "#0e8a16", description = "Override the deep-stack CI skip" } },
        comments = { { path = "src/retry.py", count = 2 } },
        description = "# use them\n\n…",
        view = { base = "origin/feature/search" } },   -- no rev: the tab's own worktree
    },
  }
end)
```

⌥S opens the tab's PR menu and sends `views` to every listener. A
listener answers with `kitchen.views`: the tab's whole menu, replacing the
last one (an open menu updates in place). Each entry's `view` takes
`kitchen.view`'s fields without `tab`. An entry's `state` (`"open"`,
`"draft"`, `"merging"` (open, in a merge queue), `"merged"` or `"closed"`)
draws GitHub's icon for the PR before its label; its `url` comes back to commands as `ctx.viewer.menu.url` while the
cursor is on it. `approved = true` draws a check after that icon. While
its row is on screen, the viewer's file list opens with its `reviewers`:
each a `state` (`"done"`, `"waiting"` on others, `"needed"` from the
author), a `name` (`team = true` draws it in that team's own color), a
`status` beside it, and `members` (a team's: their count below it, the names
on hover). Its `gates` follow under "Checks": what blocks the PR's merge,
each a `state`, a `label`, and a `note` shown on hover, or one done row
saying nothing does. A CI check's `state` draws as GitHub draws it: `"queued"`
(not started, or stale; a pending commit status whose description doesn't
say it started or is running) a yellow dot, `"running"` a yellow arc that turns
with the working rings, `"failed"` a red cross; a `"merging"` gate (the merge-queue icon, in yellow)
says where the PR is in a merge queue. Its `labels` follow under "Labels": a pill each in
its `color` (`#rrggbb`), its `description` on hover. Its `comments` (each a
`path` and a `count` of unresolved review threads) put a bubble on that
changed file's row, with the count from 2. Its `description`
(Markdown) adds two rows above the changed files: "Description", a page
with it rendered as GitHub does, and "Comments", a page with the entries
plugins set for the PR (see Conversation); ⌥K from the first changed file
goes to the comments, again to the description. A viewer on screen sends `views` itself too (when it
opens, when it shows a view the menu lacks, and every 15 s while it shows a
PR and the kitchen has focus, every 2 minutes otherwise), so these
keep up without ⌥S. Rows with the same `section` go together under that header. The kitchen adds a last row for the tab's
worktree against its diff base, unless an entry already shows exactly that.
Picking a row shows it. Kitchen preloads open PRs one at a time for the selected tab.
Closed and merged PRs load on demand. With `have`, a row whose head commit differs from what its viewer
shows is checked out again and its viewer rebuilt off screen, replacing the
one on screen once loaded; without it, a pick refreshes the row's checkout
behind it.

### Comments

```lua
kitchen.comments.set(ev.file, {
  { id = "123", line = 40, side = "new", title = "@al · L40", body = "use a `set`", dim = false,
    repo = "o/r", replies = { { title = "@bo · 2026-10-02", body = "agreed, see #12" } } },
  { body = "about the whole file" },               -- no line: drawn above the first line
})
kitchen.comments.clear(file_or_nil)

kitchen.on("comment", function(ev)
  -- ev = { file, path, line, side, start_line, start_side, text, quote, reply_to, tab }
end)
```

* Comments are notes drawn under their line (the last line of a range).
  `side = "old"` numbers lines in the diff base (a removed line; only shown
  on a diff), `"new"` (default) in the current file. Like other
  decorations, each call replaces the plugin's set for that file.
* `body` and each reply's `body` are GitHub-flavored Markdown, rendered as
  GitHub renders them: with `repo`, by GitHub's own renderer (`gh api
  markdown`, in that repo's context, so `#12`, `@user` and SHAs link), and
  otherwise (or until GitHub answers, or offline) by comrak. GitHub's CSS
  styles it and WebKit lays it out off screen; the viewer draws the image.
  Each reply is drawn under its `title`. A click on a link opens it; any
  other click moves the cursor.
* ⌘M in the viewer opens a comment field under the cursor line (or the `V`
  selection); ⌘Enter hands it to every `comment` handler and closes it, Esc
  cancels. A removed line gives `side = "old"`. `start_line`/`start_side`
  are set for ranges, `quote` is the lines' text, `tab` is the command
  context. On a row that already has a comment with an `id`, ⌘M replies:
  `reply_to` is that id. The plugin posts it and sets the comments again
  (show a faded "posting…" item meanwhile, and keep a failed one visible so
  the text isn't lost). With no handler, ⌘M says so.
* `kitchen.workspaces()` returns the same workspace and tab data as `kitchenctl --json workspace list`.
  Use it to find the tab for a worktree.
* `plugins/github` uses this for PR review comments (stored on GitHub).
* With an `author`, a comment is drawn as a GitHub-style thread card
  instead (see Cards): `heading` ("Comment on lines +40 to +41") and
  `tags` (`Outdated`, `Resolved`) atop it, then a row per post, the first
  from the comment's own card fields, then each reply's.
* With an `author` and an `id`, `collapsed = true` draws the thread as its
  header until a click on it, or Enter / zo on its row (row 0 for one above
  the first line), shows it; zc or another click hides it again. The viewer
  keeps what you opened while it lives. `plugins/github` collapses Outdated
  and Resolved threads.
* The box under the cursor line (a comment, or a ⌘⇧A answer) is outlined,
  with the keys that work on it on a pill at its edge; on a line with
  several, j / k step through them. x resolves a thread (or closes an
  answer), J / K scroll an answer, u unresolves it, yy copies its first post's `url` (see Cards).
* A comment with an `id` and `resolved = true | false` is a thread x and u
  act on: they send `resolve`,
  `ev = { id, resolve, file = { host, worktree, path, abs }, tab }`. The
  plugin changes it and sets the comments again; `plugins/github` shows the
  change at once (a resolved thread collapses) and puts it back if GitHub
  refuses. Without `resolved`, x and u do nothing.
* On a PR's Comments page the box posts to the PR's thread:
  `ev = { conversation = true, file = { host, worktree }, text, tab }`, no
  path or line (see Conversation).

### Conversation

```lua
kitchen.conversation.set({ host = "local", worktree = "/…/repo-kitchen-pr-12" }, {
  repo = "o/r",
  entries = { { id = "c123", title = "@al · 2026-12-04 12:03", body = "atlantis plan" } },
  suggestions = { { text = "atlantis apply -p infra-prod", detail = "+1 ~2 −0 · 12:05", dim = false } },
})
kitchen.conversation.showing()            -- { { host, worktree }, … } whose PR pages are on screen
kitchen.conversation.compose(tab, text)   -- the tab's viewer: its PR's Comments page, the box filled with `text`
kitchen.on("conversation", function(ev) end)   -- ev = { host, worktree, tab, open }
```

* A PR view (`{host, worktree}`: the worktree the viewer shows, as in
  `ctx.viewer.worktree`) whose menu entry has a `description` has a
  Description page and, below it in the file list, a Comments page: each
  entry (`title` in bold over its Markdown `body`, rendered as comments
  are, in `repo`) as one row, newest first ("No comments yet" without
  any). Set the entries oldest first, as GitHub lists them. Each call
  replaces the plugin's entries and suggestions for that view; the
  plugin's part goes when it unloads.
* The page opens on the newest entry, at the top, and the cursor stays on its entry
  (by `id`) when the entries change; on the newest, it follows new ones.
  An entry with more than 30 lines or a `<details>` block is clipped to 20
  rows until Enter (zo) shows it all, with its `<details>` open; zc, zR and
  zM clip and show again.
* ⌘M on either page, or `compose`, opens the box
  atop the page, above the newest entry; ⌘Enter sends `comment` with `conversation = true`.
  Under the box, the `suggestions` whose `text` holds every word of the
  box's first line drop down as it changes (⌃Space shows or hides them,
  ↑/↓ or ⌃p/⌃n move, Tab or Enter fills the box in, Esc closes the list);
  `dim` ones are drawn faded.
* `conversation` fires when the PR's description or comments come on
  screen (`open = true`) and leave it (the selected tab's viewer stops
  showing them), so the Comments row's count is fresh; refresh then and
  from a timer for `showing()` views, as for the dashboard.
* `plugins/github` sets the PR's thread (comments and review summaries with
  text), re-reads it every 15 s while shown and for 5 minutes after a post,
  and suggests Atlantis commands per project from Atlantis's comments.

### Cards

```lua
-- Fields for a comment, reply or conversation entry:
local post = { author = { name = "al", avatar = "https://avatars.githubusercontent.com/u/1?s=80", bot = false },
  at = "2026-12-04T12:03:00Z", verb = "commented",
  labels = { { text = "Member" }, { text = "plan ready", tone = "success" } },   -- tone: accent, success, attention, danger
  reactions = { { emoji = "👍", key = "THUMBS_UP", mine = true } },        -- only those someone gave
  react = "IC_kwDO…",                                       -- handed back in `react`
  url = "https://github.com/o/r/pull/1#discussion_r1" }     -- what yy copies
-- A conversation entry only:  review = "approved" | "changes_requested" | "commented" | "dismissed"

kitchen.reactions({ { emoji = "👍", key = "THUMBS_UP" } })   -- what a card's smiley offers
kitchen.on("react", function(ev)
  -- ev = { target = <react>, key, add, conversation, file = { host, worktree, path? }, tab }
end)
```

* A post with an `author` is drawn after GitHub's comment card, in the
  kitchen's colors: the author's picture (round; a rounded square for a
  `bot`), bold name, `verb` and `at` as GitHub says it ("4 minutes ago",
  "yesterday", "Dec 4"), the `labels` as pills (a `bot` gets a "bot" one),
  then the body, then the `reactions` as pills, each its emoji (yours in the accent
  color).
  On the Comments page each card sits beside a timeline rail; an entry
  with a `review` is a badge on the rail with its `verb`.
* Pictures are downloaded once into `~/.kitchen/cache/avatars/` and drawn
  from there (initials until they land; a day-old copy is fetched again).
* A post with `react` gets a smiley: a click opens a row of the
  `kitchen.reactions` choices on its card; picking one, or clicking a
  reaction pill, sends `react` (`add = false` for one you gave) and closes
  the row. The plugin adds or removes it and sets the posts again.
* `url` is the post's page: yy copies a thread's first post's, and on the
  Comments page, the entry's under the cursor.
* Every rendered Markdown (comments, the PR description, ⌘⇧V files) is
  set in Menlo, like the kitchen's terminal and code view.

### Renderings

```lua
kitchen.render.set(ev.file, {
  { line = 1, end_line = 40, markdown = "# Title\n\n- one\n- **two**" },
}, { version = ev.version })
kitchen.render.clear(file_or_nil)
kitchen.render.show(ctx.tab)       -- toggle the tab's viewer between rendered and text
```

A rendering replaces a file's text in the viewer while the viewer is in
rendered mode (`kitchen.render.show`; header `RENDERED`). Each row is
GitHub-flavored Markdown standing for source lines `line..=end_line`,
rendered as comments are (see "Comments"), in the workspace's GitHub repo.
Lines that no row covers are shown as text. A click on a link opens it, any
other click picks the row. With `version`, a rendering is shown only for
the text it was made from. In a diff, a row is marked added when one of its
lines is, and removed lines stay below it.

⌘M on a row comments on its source lines: `start_line` is the first line
of the first row, and `line` is the last line of the last row. `quote`
holds the source text. A comment shows under the row that holds its line.
A row taller than the viewer scrolls under j/k, ⌃d/⌃u, ⌃f/⌃b and gg/G
until its edge shows. `plugins/markdown` renders `.md` files this way and
binds ⌘⇧V: the whole document is one row, laid out in one pass as on GitHub
(YAML front matter shows as a `yaml` code block).

### Timers

```lua
local t = kitchen.every("pass", 3600, function()
  return { removed = 3, kept = 40 },          -- stats: name → number | string
         { [ws_id] = { removed = 1 } }        -- optional, per workspace
end, { desc = "remove done worktrees", first_delay = 60 })
t:run()   -- run it now (false while a run is going)
```

The kitchen runs `fn` every `interval` seconds (the first time after
`first_delay`, default one interval). It never starts a run while the last
one is still going, including across a reload, when the old load may still
be finishing it. Every run is recorded, kept across restarts (so a restart
doesn't bring the next run forward), and shown on the dashboard: runs, when
it last fired, how long it took, when it runs next, the error if it failed,
and the stats `fn` returned. `kitchenctl plugin timers` lists them too. A
long run may block in `kitchen.run_sync`; that's fine, but it holds up the
plugin's other callbacks meanwhile.

### Dashboard

The dashboard appears when a plugin registers a dashboard handler, adds a section or registers a timer.
With the terminal in focus, press **⌘D** or click the grid in the tab strip.
The dashboard shows plugin timers and sections for the selected workspace.

```lua
kitchen.dashboard.set(ws_id, {          -- replaces this plugin's sections there
  { title = "Disk", note = "measured 15:20", rows = {
      { label = "/System/Volumes/Data", value = "412G / 926G", fraction = 0.44 },
      { label = "the_kitchen-notifications", value = "1.9G", mark = true },
  } },
})
kitchen.dashboard.showing()             -- ids of workspaces whose dashboard is on screen
kitchen.on("dashboard", function(ev) end)  -- ev = { workspace, open }
```

`fraction` (0–1) draws a bar; `mark` highlights the row. Measure only what's
on screen: refresh from a timer for `showing()` workspaces, and right away
on the `dashboard` event. See `plugins/dashboard`.

### Misc

`kitchen.notify(msg, "info"|"warn"|"error")` (toast), `kitchen.log(...)`/`print(...)`, `kitchen.config`, `kitchen.name`,
`kitchen.json.encode/decode` (`kitchen.json.null` encodes as `null`),
`require()` from the plugin's `lua/` folder.

### Syntax grammars

Drop `.sublime-syntax` files in the plugin's `syntaxes/` folder; they're
added to the viewer's highlighter at startup (restart the kitchen after
changing them).

## Limits

Each callback has a budget of 500 million Lua instructions. Time spent on external jobs does not count.
Each plugin has a 256 MiB Lua memory limit and up to eight active `kitchen.spawn` processes.
Kitchen truncates decoration sets to 10,000 entries. Inspect errors with `kitchenctl plugin list` and `kitchenctl plugin logs NAME`.
After a crash, edit the source or reload the plugin.

## From other programs

From a Kitchen tab, publish diagnostics to `ext.<ns>` without a Lua plugin.
Outside a tab, supply `--host` and `--worktree` for a file. `--items` accepts inline JSON, a file path or `-` for stdin.

```
kitchenctl decor set app/main.py --ns mytool --items '[{"line":3,"message":"boom"}]'
```

## Design notes

The reasons behind the API, for whoever changes the host. History is in git.

* **The host owns rendering.** Plugins push data into namespaced,
  replaceable sets (neovim namespaces, Sublime `add_regions(key)`, VS Code
  `DiagnosticCollection`), and the host tracks every registration, so an
  unload or reload cleans up without the plugin's help. Decorations are never
  baked into `Doc`: per file the viewer keeps an overlay (spans, underlines,
  signs, virtual text) rebuilt only when the file's decoration generation or
  hash changes, and `CodeView` applies it while painting visible rows. The UI
  reads a per-file `Arc<FileDecor>` only when an atomic generation changed.
* **Plugin code never runs on the UI thread.** mlua with a vendored Lua 5.4,
  one Lua state per plugin on its own thread, so a hang stays in its plugin.
  WASM was deferred (edit → recompile, can't use the devbox's ruff), dylibs
  and other languages rejected. No lock is held while calling into Lua; host
  mutexes recover from poisoning and a panicking plugin thread is caught and
  marked failed, so a plugin can't wedge the UI.
* **Heavy work is external processes, run where the code lives** (the
  devbox), and the socket API (`decor.*`, `plugin.*`) gives external programs
  the same decorations as Lua. Pushes from the socket land in `ext.<ns>`;
  requests through the devbox relay can't reload plugins and run only
  `remote = true` commands.
* **Stale results are dropped, not raced.** Decorations carry the content
  hash (`blake3`, 24 hex) of the text they were made for; jobs carry the
  plugin's load generation, so results from before a reload are dropped. The
  viewer re-`stat`s its file every 3 s while visible and sends `file_changed`.
  Reload replays `file_opened` for the files the viewers hold. The watcher
  reloads once `plugin.toml` and `**/*.lua` (symlinks followed) have been
  stable for 300 ms, and after a load error waits for the next change.
* **File identity is `{host, worktree, path}`**: tabs have their own
  worktrees, so `(workspace, path)` is ambiguous. Columns are characters of
  the raw line (before tab expansion) so external tools can produce them.
* **Long-lived processes**: writes go through a writer thread (a child that
  stops reading can't block Lua), dropping the handle kills the child, and a
  local child leads its own process group, killed whole: a reload once
  killed only `uvx` and left an 11 GB ty running.
* **Providers can't wedge `gd`.** The host fails a plugin's pending requests
  when it unloads, and the viewer gives up after 20 s. The viewer doesn't race
  a text search against the provider: on agi the grep took 18–36 s, never
  won, and its late results jumped somewhere the user had left.
* **Language servers are kept on a leash**: on agi (35k Python files) ty grew
  to 27 GB answering one `gr`, so `kitchen.lsp` cancels superseded and 20 s
  old requests, restarts a server above `max_rss_mb` and keeps 3 per host.
  Servers learn of changes the viewer didn't make from a `git status` poll,
  since nothing else tells them. ty treats agi as one project from any
  directory, so nearest-marker roots started one whole-repo ty per
  sub-project; marker tiers follow ty's own rule.
* **`open`, `comment` and `views` are broadcasts**, not providers: providers
  are filetype-keyed and first-match only, and a link or a comment isn't tied
  to a file type. The GitHub plugin stores review comments on GitHub.
  The app stores plan comments locally in SQLite.
* **A PR is a view, not a tab**: checked out detached beside the repo and
  shown in the current tab's viewer, with no tmux session or agent of its
  own. The core owns the ⌥S menu and the viewer cache; plugins only say what
  the rows are. The tab's agent lists its PRs in `$KITCHEN_PRS_FILE` because
  no branch history says reliably which branches a tab made (a reused spare
  brings its reflog along). Each switch is numbered and the UI drops an older
  `ShowViewer`, so a slow first checkout can't take the screen back.
* **Markdown is rendered as GitHub renders it**: GitHub's HTML (`gh api
  markdown`; comrak meanwhile and offline), GitHub's CSS, laid out by WebKit
  in web views parked off screen whose snapshots become egui textures. egui
  widgets couldn't match GitHub's spacing, list markers and bold, and live
  web views would lag the code by a frame while scrolling, cover egui's menus
  and take keys from vim. The cost: no text selection inside rendered
  Markdown. Comment cards are HTML around the rendered body, built by the
  host from plugin data (`viewer/cards.rs`), so any plugin gets the same
  cards; their clicks come back as `kitchen:` links. Pictures are `data:`
  URLs from a disk cache, so a snapshot never waits on the network.
