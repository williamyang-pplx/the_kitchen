# Harnesses

A harness is the agent a kitchen tab runs: Claude Code or OpenCode. Each one is a
folder, `harnesses/<name>/`, compiled into `kitchenctl` (the
`kitchen-harness` crate embeds every folder at build time). A tab starts its
agent with `kitchenctl harness start <name>` on the tab's host, so devboxes
get every harness with the `kitchenctl` the kitchen uploads to them.

New tabs (⌘T, ⌘I, `kitchenctl tab new`) detect Claude Code, then OpenCode,
then use a shell. Choose Shell in the dialog or pass `--no-agent` to skip
detection. A saved preference or a task never silently falls back to a shell. Switch
it with the ⌘⇧P command "harness: open new tabs with …" or `kitchenctl harness
use <name>`: it applies at once and is saved as `default_harness` in
`~/.kitchen/settings.toml`. `kitchenctl tab new --harness <name>` picks
another for one tab. A revived tab runs the harness it was opened with.

## What a harness is

```text
harnesses/<name>/
  harness.toml   the manifest
  start.sh       starts the tab's agent (a TUI) and exec's it
  session.sh     optional: finds the agent's session, for ⌘⇧A
  ask.sh         optional: answers one ⌘⇧A question
  …              any other files the scripts use (templates, plugins)
```

`harness.toml`:

| key | type | what |
|---|---|---|
| `label` | string | its name for people: "Claude Code" |
| `binary` | string | the program it needs; bootstrap warns when a host lacks it |
| `skill_prefix` | string | what a message starts with to run a skill: `/` makes the planning prompt `/low-level-plan <task>` |
| `ask_model` | string | the ⌘⇧A model when the tab has no agent session |
| `quiet_idle` | bool, default false | its TUI redraws while it works, so a pane quiet for 20 s means it stopped |

## The script contract

`kitchenctl` writes the folder to `~/.kitchen/harnesses/<name>/` on the host
(again on every run) and runs a script with `PATH` starting with its own
directory, so `kitchenctl` in the scripts, hooks and plugins is the binary
that started them. Every script gets the tab's environment
(`KITCHEN_TAB_ID`, `KITCHEN_PLAN_FILE`, `KITCHEN_SOCKET_PATH`, …) and
`KITCHEN_HARNESS_DIR`, the folder.

| script | environment | does |
|---|---|---|
| `start.sh` | `KITCHEN_RESUME=<session id>`, or `KITCHEN_CONTINUE=1` (the newest session in the worktree), or neither; `KITCHEN_PROMPT_FILE` | exec's the agent. With a prompt file, the agent starts on its contents. Remove it after a successful handoff, or on successful exit if the agent has no receipt. Keep it on startup failure. kitchenctl refuses to start outside a kitchen tab. |
| `session.sh` | `KITCHEN_WORKTREE` (also the working directory), `KITCHEN_SESSION` (the session the tab last reported; may be empty) | prints `<session id>\t<model>` of the agent's session in the worktree (the model may be empty), or nothing |
| `ask.sh` | `KITCHEN_ASK_THREAD` (the thread's id, a v4 UUID), `KITCHEN_ASK_FORK` (the session to fork; first question only), `KITCHEN_ASK_FOLLOW_UP=1`, `KITCHEN_ASK_MODEL` (may be empty), `KITCHEN_ASKS_DIR` (a folder for the harness's own thread files) | answers the question on stdin, read-only, on stdout; exits non-zero on failure (stderr is shown). `ask.sh --close` forgets the thread. |

For ⌘⇧A, `kitchenctl harness ask` runs `session.sh` in the tab's worktree.
If it finds a session, the first question goes to a fork of it (in the
worktree, with the session's model, and a note that it is a side question);
otherwise to a fresh thread in the checkout viewed, with `ask_model`.
Follow-ups run where and with the model the first question did. A harness
without `session.sh` and `ask.sh` doesn't answer; its tabs ask through the
default harness.

The harness reports back from hooks or a plugin that run inside the tab:

- `kitchenctl agent state working|idle|needs-you`, as described in
  [cli.md](cli.md#agent-state-from-a-harness);
- `kitchenctl agent session <id>`, the session a revived tab resumes.

## The harnesses

**Claude Code** (`claude`). `start.sh` runs `claude --settings` with
`settings.json`, whose hooks report the tab's state. ⌘⇧A forks the session
with `claude -p --resume <id> --fork-session`, without the edit tools; the
threads are kept in `~/.claude/projects/-kitchen-asks/`.

**OpenCode** (`opencode`, v2). `start.sh` runs `opencode --standalone`, a
server for the tab alone: OpenCode reads `OPENCODE_CONFIG_CONTENT` in its
server, and through it the kitchen adds its plugin (`plugin/index.ts`) and
the kitchen guide (as `instructions`) to your own config. It also turns
OpenCode's own tab strip off (`OPENCODE_CLI_CONFIG_CONTENT`, over your
`cli.json`): the kitchen's tabs are the tabs, and OpenCode's would reopen
every session it remembers for the folder. On a fresh tab, `startup/tui.js`
waits for the configured primary agent's model (or the global default) and
applies its reasoning variant. It submits the first prompt only after the
model is available. If startup fails, the error shows the saved prompt path.
Resumed tabs keep their session's model. The server plugin reports
working, idle (once the session and its subagents are done) and needs-you
(a permission or a question, a subagent's too), and the session for a revived
tab. Resuming takes this worktree's newest session, not OpenCode's
project-wide `--continue`. ⌘⇧A runs `opencode run --session <id> --fork` with
the read-only `plan` agent. With `planning_skill` configured, the prompt says "Use the skill …":
OpenCode reads `~/.claude/skills`, but runs skills from
@-mentions, not `/` commands. Sign in to a provider first (`opencode auth
login`); `ask_model` is empty, so ⌘⇧A without a session uses OpenCode's own
default model.

## Adding a harness

1. Make `harnesses/<name>/` with a `harness.toml` and `start.sh` (and
   `session.sh` and `ask.sh` for ⌘⇧A). Mark the scripts executable.
2. Report state from the harness's own hook or plugin system, as above.
3. If a script needs help that is awkward in shell (parsing JSON), add a
   module to `crates/kitchen-harness` and a hidden `kitchenctl` subcommand
   for it, as `__claude-session` does for Claude Code.
4. `cargo test -p kitchen-harness` parses every manifest; add a
   `crates/kitchen-harness/tests/<name>.rs` that runs the scripts against a
   fake binary, as `tests/claude.rs` does.
5. `scripts/install.sh` rebuilds the app and the devbox `kitchenctl`.

## settings.toml

`~/.kitchen/settings.toml` overrides the kitchen's settings; it is read at
startup, and keys it leaves out keep their defaults. A bad file is reported
and ignored.

```toml
default_harness = "auto"            # auto, claude or opencode
branch_prefix = ""                  # e.g. "team/"
planning_skill = ""                 # use the built-in plan prompt
viewer_default_dirs = []            # first existing folder, otherwise the root
summary_model = ""                  # e.g. "haiku" to enable local Claude Code calls
large_repo_optimizations = false    # two spare checkouts, Git tuning, partial-clone compaction
dotfiles_local = ""                 # local checkout, e.g. "~/Documents/dotfiles"
dotfiles_remote_url = ""            # explicit Git URL for SSH host setup
dotfiles_remote_dir = "~/.dotfiles" # only used when a remote URL is set
font_size = 13.0
relative_line_numbers = true

[harnesses.claude]
ask_model = "sonnet"                # ⌘⇧A model without an agent session

[harnesses.opencode]
ask_model = ""                      # use OpenCode's own model
```

`kitchenctl guide` works offline. Both adapters include it. Add your own rules
in `~/.kitchen/instructions.md` on each host. With a dotfiles checkout enabled,
setup links `kitchen/instructions.md` there only if no file or link exists.
Setup also links `skills/<category>/<skill>/SKILL.md` directories, runs the
checkout's optional `scripts/sync_opencode_commands.py`, links OpenCode plugins,
and adds a `try-import` if the checkout has a `bazelrc`. Use a trusted checkout.
Local and remote setup are independent. The full dotfiles installer never runs.

## Upgrading a configured Kitchen

Back up your settings and bundle. Existing plugin paths stay in place. To keep
the original workflow, merge these **top-level** settings into your existing file.
Keep your existing harness and Slack fields. For a direct upgrade, quit the old
app and run `scripts/install.sh --linux --no-restart`. Apply these settings
before starting the new build. Older builds reject unknown settings.

```toml
branch_prefix = "william/"
viewer_default_dirs = ["aster"]
summary_model = "haiku"
dotfiles_local = "~/Documents/dotfiles"
dotfiles_remote_url = "https://github.com/williamyang-pplx/dotfiles"
planning_skill = "low-level-plan"
large_repo_optimizations = true
```

Move personal conventions into the supplement. See [the previous workflow](../examples/instructions.md).
Reopen the app, check `kitchenctl harness list` and `kitchenctl guide`, and
verify a remote tab before relying on remote automation. To roll back, quit,
restore the original settings and matching app bundle, and restart. The new
nullable tab comparison column is compatible with the previous app.
