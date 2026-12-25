# Testing the Kitchen

Run `cargo test --workspace` before merging changes. Use a separate, hidden app to check UI behavior.

## Clean install and custom workflows

From the source root, run:

```sh
cargo build --locked -p kitchen-app -p kitchenctl
python3 scripts/test-clean-install.py
```

The test creates temporary homes, repositories, a socket and a tmux server. It checks local Git, shell fallback, plugin discovery and host setup.
Test executables simulate agent handoffs, startup errors, plan feedback and outline failures. This test does not contact AI or Slack services.

To keep screenshots, pass a directory:

```sh
python3 scripts/test-clean-install.py "$PWD/target/clean-shots"
scripts/screenshots.sh "$PWD/target/ui-shots"
```

The second script captures the empty app first. It then adds the `dashboard`, `markdown` and `todo` plugins for the other views.
Inspect the PNGs. A successful screenshot request only confirms that the app wrote an image.

## UI changes: use a hidden test Kitchen

`KITCHEN_HIDDEN=1` keeps the window off screen, ignores mouse clicks and suppresses banners.
The app still draws frames, accepts `debug keys` and uses its own window state. Hidden mode uses the launcher's `PATH`.

Hidden mode alone does **not** isolate data, commands or host setup:

- Set both `KITCHEN_STATE_DIR` and `KITCHEN_SOCKET_PATH` for the app and CLI. An inherited socket overrides the state directory.
- Unset the caller's tab variables. Use a temporary `HOME` and `TMUX_TMPDIR` after the build.
- Use a disposable clone. Edit tabs create sibling directories. Large-repository mode also creates spare worktrees.
- Keep cleanup and login-sync plugins out of the test. Use a disposable SSH host for remote tests.
- Run the built binaries directly. The installer targets the installed app and normally restarts it.

## Recipe

Run this Bash block from the source root. The clone contains committed files only.
The recipe leaves the screenshot and log in the printed temporary directory.
The subshell restores your environment on exit. The cleanup function stops only the test processes.

```bash
(
  set -eu
  cargo build --locked -p kitchen-app -p kitchenctl
  T=$(mktemp -d /tmp/ktest-XXXXXXXX)
  echo "$T"
  unset KITCHEN_WORKSPACE_ID KITCHEN_TAB_ID KITCHEN_PLAN_FILE KITCHEN_PRS_FILE KITCHEN_DIFF_BASE
  unset TMUX TMUX_PANE
  export HOME="$T/home" TMUX_TMPDIR="$T" PATH="$PWD/target/debug:$PATH"
  export KITCHEN_HIDDEN=1 KITCHEN_STATE_DIR="$T/state" KITCHEN_SOCKET_PATH="$T/state/kitchen.sock"
  mkdir -p "$HOME" "$KITCHEN_STATE_DIR/plugins"
  cp -R plugins/markdown "$KITCHEN_STATE_DIR/plugins/"
  git clone -q . "$T/repo"
  K="$PWD/target/debug/kitchenctl"
  target/debug/kitchen-app >"$T/app.log" 2>&1 &
  APP=$!
  cleanup() {
    kill "$APP" 2>/dev/null || true
    tmux -L kitchen kill-server 2>/dev/null || true
  }
  trap cleanup EXIT
  for _ in {1..30}; do
    if [ -S "$KITCHEN_SOCKET_PATH" ]; then break; fi
    sleep 0.5
  done
  "$K" ping
  "$K" workspace new --repo "$T/repo" --name test
  "$K" tab new --title demo --no-agent
  "$K" viewer open README.md
  sleep 1
  "$K" debug keys '<cmd-shift-v>'
  sleep 3
  "$K" debug screenshot "$T/readme.png"
)
```

If the screenshot still shows gray source text, allow more time for WebKit before the screenshot step.
For automated checks, wait for the expected file, session, screen text or response instead of relying on elapsed time.

## Documentation changes

The CLI embeds `crates/kitchenctl/src/guide.md`. Rebuild `kitchenctl` before checking `target/debug/kitchenctl guide` and `target/debug/kitchenctl --json guide`.
Use an empty `KITCHEN_STATE_DIR` to inspect the base guide. A host's `instructions.md` otherwise adds local rules.
Run the [plugin quick start](plugins.md#quick-start) in an isolated instance before changing its examples.
