# Kitchen agent guide

## Identify your checkout

Run these commands before you edit files:

```sh
kitchenctl --json identify
git status --short --branch
kitchenctl plugin list
```

`caller.tab` is your terminal. `focused.tab` is the tab on screen. They can differ.
Commands normally target the caller. Outside a tab, specify a workspace or tab ID to avoid dependence on window focus.
Use `kitchenctl --json workspace list` for IDs, hosts, checkout paths and tabs.

An edit tab normally has a separate worktree and branch. A `--main-checkout` tab (`--read`) shares the workspace checkout.
**`--read` permits writes.** Preserve unrelated edits. A PR in the viewer does not change your terminal's checkout.

Tabs export `KITCHEN_WORKSPACE_ID`, `KITCHEN_TAB_ID`, `KITCHEN_PLAN_FILE`, `KITCHEN_PRS_FILE` and `KITCHEN_DIFF_BASE`.
The base can be a remote branch, a starting commit or an empty tree. To inspect the tab's changes:

```sh
base=$(git merge-base HEAD "$KITCHEN_DIFF_BASE" 2>/dev/null) || base=$KITCHEN_DIFF_BASE
git diff "$base" --
git status --short
```

## Start or contact another tab

Use these examples when the user requests separate work or a handoff:

```sh
kitchenctl harness list
kitchenctl tab list
kitchenctl worktree list --status
kitchenctl tab new --title 'investigate' --no-agent
kitchenctl tab new --branch feature/example
kitchenctl --json tab new --no-focus --prompt 'Trace startup and report the entry point.'
kitchenctl --json tab new --no-focus --task 'Add a retry test'
```

- `--title` names a tab. `--prompt` starts a direct request. `--task` starts a plan. Both message modes need an agent.
- `--prompt-file` and `--task-file` accept a path or `-` for stdin. Direct prompts from another tab include a note about the sender.
- `--harness NAME` selects one agent for that tab. With `auto`, Kitchen prefers Claude Code, then OpenCode. An ordinary tab can use a shell.
- `--branch` can return an existing tab without submitting a new message. A new tab ID does not prove that the agent started.

Replace `TAB_ID` with the returned `id`. Check the screen before sending text. A shell can interpret that text as commands.

```sh
kitchenctl tab read-screen --tab TAB_ID --scrollback 100
kitchenctl tab send --tab TAB_ID --enter 'Summarize the findings.'
```

`needs-you` means the agent needs input. `idle` does not prove success. Check the actual results before reporting completion.
If the CLI loses a response, inspect the tab list before you repeat a request.

## Work on a planning task

1. Follow the task's planning instructions. Use the named skill only if the request specifies one.
2. Create the parent directory with `mkdir -p "$(dirname "$KITCHEN_PLAN_FILE")"`.
3. Write the full Markdown plan to `$KITCHEN_PLAN_FILE`. Include the proposed changes and tests.
4. Run `kitchenctl plan ready`. The user reviews the file with ⌘⇧I.
5. For each revision, read `kitchenctl plan comments`. Update the plan and keep item IDs stable.
6. Run `kitchenctl plan resolve ID` for each addressed comment. Run `kitchenctl plan ready` again.
7. Wait for the user's approval before implementing a plan requested this way. Resolving a comment does not grant approval.

## Show work and discover extensions

`kitchenctl viewer open PATH --line 42 --diff` selects the tab and opens the viewer.
Use `kitchenctl notify --title 'Tests passed'` for a status update. A notification does not submit work.

Plugins are optional. Use `kitchenctl plugin list` to find commands. Run one with `kitchenctl plugin run NAME.COMMAND`.
A review plugin can handle `kitchenctl viewer open-pr owner/repo#123` and `$KITCHEN_PRS_FILE` (one number or link per line, base PR first).
Only use integrations that the host provides.

From inside a tab, an external tool can publish diagnostics without a plugin:

```sh
kitchenctl decor set app/main.py --ns mytool --items '[{"line":3,"col":5,"severity":"error","message":"example"}]'
kitchenctl decor clear app/main.py --ns mytool
```

Lines and columns start at 1. Columns count characters. End columns are exclusive.

## Errors and offline use

Use `kitchenctl COMMAND --help` for flags. Exit codes: 0 success, 1 refused or failed, 2 usage error, 3 connection failure.
When the app is unreachable, `tab list`, `tab send`, `tab send-key` and `tab read-screen` can use this host's tmux sessions.
There is no offline selection. Outside a tab, pass `--workspace` for the list and `--tab` for the other operations.
`kitchenctl guide` works offline and includes this host's optional `~/.kitchen/instructions.md`.
