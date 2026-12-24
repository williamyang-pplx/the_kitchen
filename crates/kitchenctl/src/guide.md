# kitchenctl — agent guide

You are in a Kitchen tab. `kitchenctl identify` shows your workspace, tab,
worktree, branch and plan file. Commands default to your tab, even when the
user is looking at another one. Use `--json` for machine-readable results.

## Workspaces and tabs

A workspace is a Git checkout on the Mac or an SSH host. An edit tab has its
own worktree and branch. A main-checkout tab (`--read`) shares the workspace
checkout; it does not enforce read-only access. Check `git status` before editing.

Tabs export `KITCHEN_WORKSPACE_ID`, `KITCHEN_TAB_ID`, `KITCHEN_PLAN_FILE`,
`KITCHEN_PRS_FILE` and `KITCHEN_DIFF_BASE`. The comparison base can be a remote
branch, a local starting commit or an empty tree. To see changes, use:

```sh
base=$(git merge-base HEAD "$KITCHEN_DIFF_BASE" 2>/dev/null) || base=$KITCHEN_DIFF_BASE
git diff "$base" --
git status --short
```

## Common commands

```sh
kitchenctl workspace list
kitchenctl tab list
kitchenctl worktree list --status
kitchenctl harness list
kitchenctl tab new --title "investigate" --no-agent
kitchenctl tab new --branch feature/example
kitchenctl tab new --task "Plan a retry policy"
kitchenctl tab new --prompt-file next.md --no-focus
kitchenctl tab new --read --prompt "Explain this checkout"
kitchenctl tab read-screen --tab 2 --scrollback 200
kitchenctl tab send --tab 2 --enter "message"
kitchenctl tab send-key --tab 2 C-c
kitchenctl viewer open src/lib.rs --line 42 --diff
kitchenctl notify --title "Tests passed"
```

Use IDs, names or 1-based indexes for workspaces and tabs. `--prompt` sends a
first message directly. A prompt from another tab includes a note about the
sender's checkout. `--harness NAME` selects a specific agent for one tab.
A tab receipt confirms creation; check its screen for launch errors.

## Planning

When started with a planning task, follow its instructions. Write the complete
plan to `$KITCHEN_PLAN_FILE` and run `kitchenctl plan ready`. Read feedback with
`kitchenctl plan comments`, revise the file, and mark each addressed comment
with `kitchenctl plan resolve <id>`. Run `kitchenctl plan ready` after revisions.
Wait for the user's approval before implementing a plan requested this way.

## Extensions and diagnostics

Use `kitchenctl plugin list` to discover installed commands. Plugins are
optional. Use `kitchenctl plugin run <name.command>` or `kitchenctl plugin logs
<name>`. A review plugin can use `kitchenctl viewer open-pr <link>` and the
tab's PR list (`$KITCHEN_PRS_FILE`, one number or link per line, stack bottom
first). Viewer navigation falls back to text search without a language server.

```sh
kitchenctl decor set app/main.py --ns mytool --items '[{"line":3,"col":5,"severity":"error","message":"example"}]'
kitchenctl decor clear app/main.py --ns mytool
```

Lines and columns are 1-based; end columns are exclusive. Use
`kitchenctl <command> --help` for details. Exit codes: 0 success, 1 refused,
2 usage error, 3 unreachable. If the Mac app is away, tab list, send, send-key
and read-screen can still use the current host's tmux. Specify `--tab` for
other tabs; there is no focused tab offline.
