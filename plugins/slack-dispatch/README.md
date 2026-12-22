# Private Slack dispatch

One Slack app listens on a Services devbox over Socket Mode. It stores commands in SQLite and uses the existing Kitchen relay to open a tab. The Mac plugin only returns the tab's explicit answer. Nothing listens on an inbound network port.

## Commands

Use a **new top-level message** in the dedicated private channel. Select the actual Computer mention in Slack.

```text
@Computer kitchen-dispatch list
@Computer kitchen-dispatch Investigations: Find the cause of the failed check. Report only.
@Computer kitchen-dispatch status kd-0123456789abcdef01234567
```

You can substitute an allowed workspace ID for its name. Use plain text (up to 8 KiB for the prompt). Edits, thread replies, attachments and bot messages cannot start tabs. The mention goes to Computer too, but Kitchen reads the original Slack event directly. Computer does not authorize the launch. An accepted request starts the normal agent with your permissions, in a new worktree, without switching focus.

Kitchen posts a receipt in the original thread, then updates it:

- **Queued:** saved on the listener. If the Mac is asleep, Kitchen waits for the relay to return.
- **Started:** Kitchen returned a tab ID. This does not mean the agent finished or signed in successfully.
- **Failed:** check the workspace or permissions. The listener does not choose another workspace.
- **Start unconfirmed:** check the tab titled with the receipt. `status` checks for it again. A lost create response never triggers a second create.
- **Reply:** the first short answer submitted by the agent. Everyone in the channel can read it. An update does not necessarily wake Computer or a Teammate.

If there is no receipt, check the listener before repeating the command. A new post is a new request. Slack redelivery and history replay of the same message are deduplicated. An interrupted Slack post may duplicate a receipt, not a tab.

## Setup (opt-in)

1. Obtain workspace approval for a dedicated internal Slack app and permission to run it on the listener host. Enable [Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/), issue an app token with `connections:write`, and subscribe to the `message.groups` bot event. Install with `groups:history` and `chat:write`. A subscription to `app_mention` alone cannot see mentions of Computer. Invite only William, Computer and Kitchen to one private, non-shared channel. Keep the app out of other channels.
2. Keep a Services workspace open on the listener host (initially `llm-api-wire`). From that host, verify `kitchenctl --json workspace list` returns the intended workspace IDs and exact names. The listener uses `~/.kitchen/kitchen.sock` directly. Do not copy the gateway credentials or run a second Socket Mode consumer for this app.
3. On the listener host, install this folder from the approved revision in a private, stable directory. Use Python 3.12. From that directory:

   ```sh
   umask 077
   uv venv --python 3.12 .venv
   uv pip install --python .venv/bin/python -r requirements.txt
   mkdir -p ~/.local/bin ~/.config/kitchen-slack-dispatch
   ```

   Install an executable wrapper at `~/.local/bin/kitchen-slack-dispatch` (substitute the absolute paths):

   ```sh
   #!/bin/sh
   exec /path/to/slack-dispatch/.venv/bin/python -I /path/to/slack-dispatch/dispatch.py "$@"
   ```

4. Create `~/.config/kitchen-slack-dispatch/config.toml` on the listener. Replace the example IDs and timestamp. `since` is a Slack message `ts`, **not** the permalink's digits without a decimal. Use a marker posted in the channel before the test.

   ```toml
   observe = true
   team = "T123"
   channel = "C123"
   owner = "U123"
   computer = "U456"       # Computer bot user, i.e. mention target
   computer_app = "A456"   # shared Computer app, never a sender grant
   kitchen_app = "A789"    # receiving app
   since = "1800000000.000001"
   socket = "/home/dev/.kitchen/kitchen.sock"

   [routes]
   Investigations = "23b54c63"

   [owner_grant]
   actions = ["dispatch", "list", "status"]
   workspaces = ["23b54c63"]

   # Optional identity observation only. Never use Computer's shared identity.
   # [observers.pr_reviewer]
   # app_id = "A987"
   # bot_id = "B987"
   ```

5. On the Mac, link this folder as `~/.kitchen/plugins/slack-dispatch`. Add the following to `~/.kitchen/plugins.toml` and verify `kitchenctl plugin list` shows the command. An empty listener host disables replies.

   ```toml
   [slack-dispatch]
   listener_host = "llm-api-wire"
   ```

6. Supply `SLACK_APP_TOKEN` and `SLACK_BOT_TOKEN` **only** to the listener via approved secret delivery. Keep them out of the wrapper, shell arguments, agent environments, logs and synced dotfiles. Run `~/.local/bin/kitchen-slack-dispatch listen` under a host-side supervisor. Verify restart on failure and after Devbox resume on an isolated test box. Use a single active instance. The Mac's gateway plugin does not supervise this process.

## Cutover

With `observe = true` (the default), the listener acknowledges events and logs matching actions without posting, launching or consuming history. Verify the team, actual mention, owner, channel, and rejection of user-attributed app posts. Do not activate if automated posts can impersonate the owner. Confirm the old Computer dispatch action cannot launch the same jobs in this channel. Keep the separate PR review path outside the pilot.

Stop the observing process. Set `since` to a **fresh** activation marker after the experiments, then run `~/.local/bin/kitchen-slack-dispatch enroll` once. Set `observe = false` and restart `listen`. On connection and reconnection it catches up on top-level messages since the last completed history scan. The live hook does not wait for that scan. A paused listener cannot acknowledge new work; recovery depends on Slack retention. Edits or deletions do not cancel work already accepted.

Start with `list`, then a harmless `Reply pong only; no repository changes.` Verify the tab and thread. Repeat in a disposable setup with Kitchen offline, then reconnect. Verify exactly one tab, the same receipt and a returned answer. Do not pause the live gateway box for testing.

### Answering from a tab

Write at most 2048 UTF-8 bytes to `.kitchen/tabs/$KITCHEN_TAB_ID/slack-dispatch/reply.txt` in the tab's worktree. Run `kitchenctl plugin run slack-dispatch.reply` in that tab. The CLI confirms command invocation. The Mac reports when the listener has stored the answer. Retry the same file if the Mac was offline or the listener was unavailable. Neither harness needs transcript access. No Slack destination is accepted from a tab.

### Teammates

Observer entries match the sending bot and app IDs, not a display name or the receiving app. They cannot launch work, look up receipts or submit replies. Validate a reviewer's proactive top-level post and its history replay before granting any future action. Shared Computer fallback is not proof of a Teammate's identity. Future reviewers need a separate activation cutoff, a reviewed repo/PR/head-based work key, and a fixed action and route. Review access must not imply implementation or posting privileges.

## Recovery and rollback

The ledger is `~/.local/state/kitchen-slack-dispatch/dispatch.sqlite3` on persistent Home Storage. Keep it private. Prompts clear on launch outcome; delivered reply text clears after seven days. Keep receipt IDs, original message IDs and the checkpoint. Protect backups and account for Slack retention separately. `enroll` will not overwrite a ledger. If it is lost, stale, or the installation identity changes, stop intake, reconcile existing tabs and messages, and choose a new cutoff before re-enrollment. Do not replay a stale snapshot.

Stop the listener before changing grants. Restart to recheck queued work and retry parked notices after fixing auth or channel access. Revocation does not terminate an existing tab. To roll back, stop the listener, inspect queued and uncertain work, disable the plugin, revoke dedicated Slack credentials, and reconcile before restoring a previous dispatcher. Keep the old ledger out of any new installation.

## Offline checks from the Kitchen root

```sh
uv run --no-project --python 3.12 --with-requirements plugins/slack-dispatch/requirements.txt python -B -m unittest discover -s plugins/slack-dispatch -p 'test_dispatch.py'
cargo test -p kitchen-app slack_dispatch_reply
cargo test --workspace
```
