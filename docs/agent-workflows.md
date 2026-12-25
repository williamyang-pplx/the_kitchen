# Working with agents in the Kitchen

Use this guide to start an agent or automate a Kitchen tab. For development on the Kitchen itself, see [repository instructions](../CLAUDE.md).

## Start an agent

A **harness** connects Kitchen to an agent executable. The Mac app and remote CLI include adapters for Claude Code and OpenCode v2.
Install the agent itself on the workspace host. Sign in and check that it works in a terminal there.
For OpenCode, set the default model in the [OpenCode settings](https://opencode.ai/docs/config#model) before a prompt or task launch.

```sh
kitchenctl harness list
kitchenctl tab new --title 'investigate' --harness opencode
```

The `*` marks the preference for the caller's workspace, or the selected workspace outside a tab. Detection checks executables, not accounts or model access.
`kitchenctl harness use claude` sets a global preference for future tabs. Use `kitchenctl harness use auto` to restore automatic selection.
An explicit choice does not fall back to a different agent. Existing tabs retain their original harness.

| Goal | Example | What happens |
|---|---|---|
| Interactive session | `kitchenctl tab new --title 'search'` | With `auto`, Kitchen tries Claude Code, then OpenCode, then a shell. A title is not a prompt. |
| Direct request | `kitchenctl tab new --prompt 'Explain the search index'` | The agent gets the message without a planning step. |
| Plan before edits | `kitchenctl tab new --task 'Add a search filter'` | The agent gets planning instructions and the path for the plan. |
| Shell only | `kitchenctl tab new --no-agent` | No agent starts. |
| Shared checkout | `kitchenctl tab new --read --prompt 'Describe the current diff. Do not edit.'` | The agent runs in the workspace checkout. `--read` does not restrict its tools. |

Use only one initial message option. For longer messages, use `--task-file PATH` or `--prompt-file PATH`.
Use `-` as the path for standard input. The CLI reads the file on the caller's host.

## First steps inside a tab

Run these commands before you edit files:

```sh
kitchenctl --json identify
git status --short --branch
kitchenctl plugin list
```

`caller.tab.id` identifies your tab. `focused.tab` identifies the tab on screen. They can differ.
Outside a Kitchen tab, the caller fields can be null. Use the IDs from `kitchenctl --json workspace list` for scripts.

| Variable | Meaning |
|---|---|
| `KITCHEN_WORKSPACE_ID`, `KITCHEN_TAB_ID` | Default targets for commands from this tab |
| `KITCHEN_DIFF_BASE` | Comparison reference, starting commit or empty tree |
| `KITCHEN_PLAN_FILE` | This tab's Markdown plan file |
| `KITCHEN_PRS_FILE` | Optional list of pull requests for a review plugin |
| `KITCHEN_SOCKET_PATH` | Explicit socket path when set. Remote tabs normally use the host's default relay socket. |

The viewer can show a different checkout, such as a pull request. Terminal commands still run in the tab's own worktree.
To reproduce the tab's normal diff, run:

```sh
base=$(git merge-base HEAD "$KITCHEN_DIFF_BASE" 2>/dev/null) || base=$KITCHEN_DIFF_BASE
git diff "$base" --
git status --short
```

The fallback handles a repository without a first commit. `git status` also lists untracked files.

## Review a plan together

1. **Agent:** Write the plan as Markdown to `$KITCHEN_PLAN_FILE`. Create the parent directory if necessary.
2. **Agent:** Run `kitchenctl plan ready`. This notifies the user and refreshes the reviewer.
3. **User:** Press **⌘⇧I**. Move to a line or select a range with `V`. Press **⌘M** to enter a comment.
4. **User:** Press **⌘Enter** to save the comment locally. Repeat for other lines.
5. **User:** With the field closed, press **⌘Enter** to send open comments to the agent.
6. **Agent:** Run `kitchenctl plan comments`. Revise the plan and keep item IDs stable.
7. **Agent:** Run `kitchenctl plan resolve ID` for each addressed comment. Run `kitchenctl plan ready` again.
8. **User:** Give approval in the terminal when the plan is ready for implementation.

`plan ready` and `plan resolve` do not grant approval. For a planning task, wait for the user's approval before implementation.
If the tab has no active agent, the comments stay local. The reviewer uses the newest plan file for this tab.

## Hand off a separate task

From a Kitchen tab, send a self-contained prompt without changing focus:

```sh
kitchenctl --json tab new --title 'trace startup' --no-focus --prompt-file - <<'PROMPT'
Trace the startup path. Report the entry point and the first filesystem write.
Do not change files. Send a short summary back to the originating tab.
PROMPT
```

Kitchen appends the sender's tab ID, worktree, branch and plan path to a direct prompt from a tab.
A new worktree does not contain the sender's uncommitted edits. Include any required paths or context in the message.

1. Save the returned `id`. Use it as `TAB_ID` in the examples below.
2. Check `kitchenctl tab read-screen --tab TAB_ID --scrollback 100` for startup errors or questions.
3. Before you send text, check which program is active. `tab send` types into that program, including a shell.
4. To send a follow-up to an active agent, run `kitchenctl tab send --tab TAB_ID --enter 'Summarize your findings.'`.

A tab receipt confirms tab creation or reuse. It does not confirm that the agent accepted the prompt.
`--branch` can return an existing tab without starting another agent or submitting a new first message.
If a request loses its response, inspect `kitchenctl --json tab list` before you retry. A second request can create another worktree.

`working`, `idle` and `needs-you` describe agent activity. `idle` does not mean that tests passed.
If the agent needs input, read the screen and tell the user what it needs. Report the actual changes and test results separately.

## Ask about a line

In the viewer or plan, press **⌘⇧A** on a line or selection. Type the question and press **Enter**.
Kitchen uses a separate thread on the tab's host. If the harness finds a session, it forks that session for context.
Otherwise it starts a fresh thread. A shell tab can use the default harness if available.

Ask a follow-up in the field below the answer. Use `J` / `K` to scroll and `x` to close the highlighted answer.
**Esc** closes the field. **⌘⇧A** on the same lines reopens it.
The agent gets instructions to answer without edits. See [harness details](harnesses.md) for the tools each adapter uses.

## Supply your own instructions

`kitchenctl guide` prints the [embedded guide](../crates/kitchenctl/src/guide.md) plus the current host's `~/.kitchen/instructions.md`, if present.
Claude Code receives it through a session-start hook. OpenCode loads a copy from the tab directory at launch.

1. On the agent host, add your conventions to `~/.kitchen/instructions.md`. See [a starter example](../examples/agent-instructions.md).
2. Run `kitchenctl guide` on the same host. Check that your text appears once at the end.
3. Start a new agent tab to use the updated guide.

To invoke an installed planning skill, set `planning_skill = "design"` in the Mac's `~/.kitchen/settings.toml` and restart Kitchen.
The skill must exist on the agent host. An empty value uses the built-in prompt.
The supplement applies to every new agent session on that host. Keep project-specific rules in the repository's own agent instructions.
See [host setup](harnesses.md#settingstoml) for optional dotfiles distribution.

## Optional tools and recovery

- [GitHub](integrations.md#github-review) uses `$KITCHEN_PRS_FILE`. List one number or link per line, with the base PR first.
- [Diagnostics](plugins.md#from-other-programs) work without a Lua plugin. Use an independent namespace for each tool.
- [Offline mode](cli.md#transport) supports four tab commands on the current host. `kitchenctl guide` also works without the app.
- If the agent exits at launch, inspect the terminal for the saved prompt path. Check the agent setup before resubmission.
- If a checkout already exists after a failed launch, use `kitchenctl tab new --branch BRANCH` to reuse it.

See the [CLI reference](cli.md) for targeting rules, response formats and exit codes.
