# the kitchen: notes for agents

These instructions apply to changes in the Kitchen repository. For an agent working inside a Kitchen tab, see [the agent guide](docs/agent-workflows.md).
Run `kitchenctl guide` for the installed version and host-specific instructions.

## Git workflow: branch first, then merge into main

Several agents may work in this repo at the same time. Don't commit
straight to `main`:

1. Before you change anything, create a branch from an up-to-date `main`,
   e.g. `git fetch origin && git switch -c <topic> origin/main`. Use a
   separate worktree if another agent is using this checkout.
2. Commit your work on that branch.
3. When it's done and tested, merge it into `main`. First bring in what
   landed meanwhile (`git fetch origin && git rebase origin/main`, or merge
   `origin/main` into the branch), resolve conflicts, and re-run
   `cargo test --workspace`.
4. Push `main` (or the branch, if asked) only when William asks.

Never reset, force-push or rewrite `main`, and never discard uncommitted
changes you didn't make: they may belong to another agent.

## Testing UI changes: run the kitchen hidden

Build `kitchen-app` and `kitchenctl` from your checkout. Use the
[isolated test recipe](docs/testing.md#recipe) with a disposable clone.
Set `KITCHEN_HIDDEN=1`, `KITCHEN_STATE_DIR`, `KITCHEN_SOCKET_PATH`, `HOME` and `TMUX_TMPDIR` for the test.
Clear inherited tab and tmux variables. Use the matching CLI to drive the app and inspect `debug screenshot` PNGs.
Never drive the live Kitchen for UI tests.

## Public documentation

Keep [the first-session guide](docs/getting-started.md), [agent workflows](docs/agent-workflows.md),
[CLI reference](docs/cli.md) and [embedded guide](crates/kitchenctl/src/guide.md) consistent with the code.
Describe optional integrations separately from fresh-install behavior. Keep personal conventions in the host's `instructions.md`.
