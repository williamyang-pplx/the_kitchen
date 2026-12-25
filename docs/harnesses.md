# Agent harnesses and settings

A harness is the adapter between the Kitchen and an agent. Claude Code and OpenCode v2 have built-in adapters.
The agent executables and their accounts are separate. See [your first agent session](agent-workflows.md) for setup and examples.

## Choose an agent

Run `kitchenctl harness list` on the workspace host. The list shows the adapters in the build.
`*` marks the preference. `(not detected)` means the host probe did not find that executable.
For **auto**, Kitchen picks the first detected adapter in build order: Claude Code, then OpenCode in the standard build.
If neither exists, ordinary tabs open a shell. Tasks and prompts require an agent.

| Scope | Command | Effect |
|---|---|---|
| Future tabs on all hosts | `kitchenctl harness use opencode` | Save the choice immediately on the Mac. **⌘⇧P** offers the same action. |
| Automatic selection | `kitchenctl harness use auto` | Use the tools on each host. |
| One tab | `kitchenctl tab new --harness claude` | Override the preference for this tab. |
| One shell | `kitchenctl tab new --no-agent` | Start a terminal without an agent. |
| Refresh detection | `kitchenctl workspace bootstrap` | Recheck tools and repeat host setup for this workspace. |

An explicit choice does not fall back to another agent. A restored tab retains its original harness and last reported session ID.
If no ID exists, the adapter looks for a recent session in that worktree. A shell tab does not restart a previous `--command`.

## settings.toml

The Mac app reads `~/.kitchen/settings.toml` at startup. The file is optional.
Missing fields use the defaults below. An invalid file or unknown field causes the app to report the error and ignore the file.
An unknown harness name falls back to `auto` with a warning.

Put top-level settings **before** any `[harnesses.…]` section. `kitchenctl harness use` updates only `default_harness` and preserves comments.

```toml
default_harness = "auto"
branch_prefix = ""
planning_skill = ""
viewer_default_dirs = []
summary_model = ""
large_repo_optimizations = false
dotfiles_local = ""
dotfiles_remote_url = ""
dotfiles_remote_dir = "~/.dotfiles"
slack_read_enabled = false
# Omit slack_self_user_id to disable self-DMs.
font_size = 13.0
relative_line_numbers = true

[harnesses.claude]
ask_model = "sonnet"

[harnesses.opencode]
ask_model = ""
```

| Setting | Behavior |
|---|---|
| `branch_prefix` | Prefix for new branches. Include the slash in `"team/"`. Existing branches keep their names. |
| `planning_skill` | Empty uses the built-in planning prompt. A nonempty value names a skill on the agent host. |
| `viewer_default_dirs` | Repository-relative folders in priority order. With no changes, the viewer opens the first match or the root. |
| `summary_model` | Empty keeps outlines local. A model such as `"haiku"` sends source to `claude -p` on the Mac, even for remote files or OpenCode tabs. |
| `large_repo_optimizations` | Enables two spare worktrees, repository tuning and partial-clone pack compaction. Background fetch runs independently. |
| `font_size`, `relative_line_numbers` | Text size and line numbering in the viewer and plan. |
| `ask_model` | Model for a fresh inline question. An empty value uses the adapter's own default. A fork uses its session's model. |
| `slack_read_enabled`, `slack_self_user_id` | Independent opt-ins for the [Perplexity Slack helpers](integrations.md#perplexity-slack-helpers). |

### Personal instructions and dotfiles

`kitchenctl guide` appends `~/.kitchen/instructions.md` from the host where the command runs.
This works without a dotfiles repository. Start a new tab to load changes. See [a minimal example](../examples/agent-instructions.md).

`dotfiles_local` points to an existing Mac checkout. `dotfiles_remote_url` enables a clone or fast-forward pull on SSH hosts.
`dotfiles_remote_dir` selects the destination. The directory alone does not enable sync.
Only use a trusted checkout. Setup can run its `scripts/sync_opencode_commands.py` with Python 3.

On each enabled host, setup can also:

- Link `kitchen/instructions.md` if the destination has no file or symlink.
- Link skills from `skills/<category>/<skill>/SKILL.md` into the Claude Code, Codex and OpenCode skill directories.
- Link extensions from `opencode/plugins/` into `~/.config/opencode/plugins/`.
- Add a `try-import` to `~/.bazelrc` if the checkout contains `bazelrc`.

Setup can replace skill and extension symlinks. It leaves real files in place. It never runs the full dotfiles installer.
A failed optional refresh does not block remote CLI installation. Disabling refresh does not undo earlier links or imports.

## Upgrading a configured Kitchen

1. Back up `~/.kitchen/settings.toml`, your personal instructions and `~/Applications/The Kitchen.app`.
2. Quit the old app. From the source checkout, run `scripts/install.sh --no-restart`. Add `--linux` for SSH support.
3. Merge any preferences you want to retain into your existing settings. Keep your existing harness and Slack settings.
4. Put personal agent rules in `~/.kitchen/instructions.md` on each host, or use [dotfiles](#personal-instructions-and-dotfiles).
5. Launch `open "$HOME/Applications/The Kitchen.app"`. Run `kitchenctl ping`, `kitchenctl harness list` and `kitchenctl plugin list`.
6. Check `kitchenctl guide` on each host. Open a new tab to check the branch prefix and agent.

Older builds reject new keys. To roll back, quit the new app and restore the original settings and bundle together.
The nullable tab comparison column is compatible with the previous app. Existing plugin links still need their source directories.

### Previous personal defaults

This example reproduces the original maintainer's workflow. It requires that specific dotfiles checkout and skill.
For a new installation, use the neutral defaults above. The [personal guide example](../examples/instructions.md) also assumes those integrations.

```toml
branch_prefix = "william/"
viewer_default_dirs = ["aster"]
summary_model = "haiku"
dotfiles_local = "~/Documents/dotfiles"
dotfiles_remote_url = "https://github.com/williamyang-pplx/dotfiles"
planning_skill = "low-level-plan"
large_repo_optimizations = true
```

## Built-in adapters

**Claude Code.** The adapter passes [`settings.json`](../harnesses/claude/settings.json) to `claude --settings`.
A SessionStart hook prints the guide. Other hooks report activity and the session ID.
For inline questions, the adapter uses `claude -p --resume ID --fork-session` when it finds a session.
It excludes Edit, Write and NotebookEdit. Separate question transcripts go to `~/.claude/projects/-kitchen-asks/`.

**OpenCode v2.** The adapter runs `opencode --standalone` with a server for each tab.
It adds the Kitchen server plugin and the tab's `opencode-guide.md` through `OPENCODE_CONFIG_CONTENT`.
`OPENCODE_CLI_CONFIG_CONTENT` disables the OpenCode tab strip for this process.
For a new session, the startup extension waits for the configured primary agent's model or global model.
A first message needs a configured model. A startup error reports the saved prompt path.
The server plugin reports activity and the root session ID. Inline questions use `opencode run` with the `plan` agent.
A fork uses `--session ID --fork`. The adapter excludes question threads from session recovery.

## Adding a harness

The build embeds every `harnesses/<name>/` folder in `kitchenctl`. Copying files into the runtime cache does not install a harness.

1. Add `harnesses/<name>/harness.toml` and executable `start.sh` in the source tree.
2. For inline questions, add executable `session.sh` and `ask.sh`.
3. Report [agent state and session IDs](cli.md#agent-state-from-a-harness) through the agent's hooks.
4. Add a fake-executable test under `crates/kitchen-harness/tests/`. See [the Claude example](../crates/kitchen-harness/tests/claude.rs).
5. Run `cargo test -p kitchen-harness`. Rebuild the app and CLI together. For SSH hosts, use `scripts/install.sh --linux`.

### Manifest

| Key | Type | Purpose |
|---|---|---|
| `label` | String | Name in the UI |
| `binary` | String | Executable for host detection |
| `skill_prefix` | String | Prefix for a configured planning skill. For example, `/` produces `/design TASK`. |
| `ask_model` | String | Default model for fresh questions. Can be empty. |
| `quiet_idle` | Boolean, default `false` | Use a 20-second quiet threshold instead of 200 seconds for the activity fallback. |

## The script contract

The CLI refreshes `~/.kitchen/harnesses/<name>/` on the host for each invocation.
It sets `KITCHEN_HARNESS_DIR`, puts its own directory first on `PATH` and appends `~/.local/bin`.
Use the CLI on that path for hooks and reports. Do not assume that side-question scripts run inside the tab shell.

- **`start.sh`** runs in the worktree. `KITCHEN_TAB_ID` and `KITCHEN_PLAN_FILE` are required. Keep the agent in the foreground.
  `KITCHEN_RESUME` gives the session ID. `KITCHEN_CONTINUE=1` requests the latest session. Neither is set for a fresh tab.
  If `KITCHEN_PROMPT_FILE` exists, submit its contents once. Remove it after successful handoff or successful exit. Preserve it on startup failure.
- **`session.sh`** runs in `KITCHEN_WORKTREE`. `KITCHEN_SESSION` is an optional hint. Print `<session id>\t<model>` or nothing. The model can be empty.
- **`ask.sh`** reads one question from stdin. Print only the answer to stdout. Report errors on stderr and exit nonzero.
  `KITCHEN_ASK_THREAD` identifies the thread. `KITCHEN_ASKS_DIR` holds thread files. `KITCHEN_ASK_MODEL` is optional.
  `KITCHEN_ASK_FORK` identifies the session for the first question. `KITCHEN_ASK_FOLLOW_UP=1` continues the thread.
  `ask.sh --close` removes the thread's files.

When the adapter finds a session, the fork runs in the tab's worktree. Otherwise the question runs in the checkout on screen.
Follow-ups use the first question's directory and model. If the adapter lacks either question script, Kitchen tries the default harness.
