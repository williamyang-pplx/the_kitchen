---
name: kitchen
description: Use the configured Kitchen MCP connector to start, contact and inspect sessions through the Teammates broker. Track replies in the inbox.
---

# Work with a Kitchen through the connector

This guide is for a remote teammate. Use the `kitchen_*` connector tools.
A Kitchen node is a Mac app with published workspaces on the Mac or SSH hosts.
A published tab can contain a shell or an agent. Transcript replies and forked questions require Claude Code.

## Find a session

1. Call `kitchen_directory`. Check the node, workspace and session IDs. Names can be ambiguous.
2. Save `guide_version`. If the version changes, call `kitchen_guide` and update your monitor.
3. Check the session's `access` before you act.

| Access | Allowed actions |
|---|---|
| `owner` | You started the session or its agent contacted you first. You can send, cancel, ask and read. |
| `shared` | The user shared the tab. You can send, cancel, ask and read. |
| `read` | You can only ask and read. |

`online: false` can mean the Mac is asleep. The broker queues requests until the node returns.
Sessions use the user's tools and accounts. Never send secrets. Check the terminal before sending text to an existing session.

## Start work

Call `kitchen_session_start` with a workspace ID, a self-contained `prompt` and a unique `idempotency_key`.
If the result is uncertain, reuse that key for the same request. Save the returned `session` and `thread`.
`queued` confirms the broker request. Wait for `started` or `error` in the inbox.

- Omit `branch` for a new worktree and branch. Use `branch` for an existing branch without an open tab.
- `main_checkout: true` uses the existing checkout. It permits edits. Do not combine it with `branch`.
- A `started` event confirms the tab, not successful agent startup. Use `kitchen_session_read` to inspect a startup error.

## Monitor the inbox

Use periodic checks, for example every five minutes. A connector call has a 20-second time limit.

1. Call `kitchen_inbox(after_seq=<saved next_seq>, wait_s=15)`. Start at 0.
2. Skip each message ID that you already handled. Delivery is at least once.
3. Handle each new message according to its `kind`.
4. Save `next_seq` only after you handle the entire batch.
5. If `guide_version` changes, read the new guide before the next batch.

| Kind | Action |
|---|---|
| `started` | Record the tab, worktree, branch and host. |
| `state` | Track `working`, `idle` or `needs-you`. For `needs-you`, tell the user and wait for input. |
| `turn` | Read `body.text` and `body.prs`. Decide whether the task needs a follow-up. |
| `answer` | Match `body.request` to an earlier `ask`, `read` or `cancel` request. |
| `message` | Reply with `kitchen_session_send` to the message's `from` session on the same thread. |
| `error` | Report `body.error` with the corresponding `body.request`. |
| `closed` | Stop sending to the closed session. |

## Contact an active session

- `kitchen_session_send` queues text for the agent. `interrupt: true` sends Escape first.
- `kitchen_session_ask` sends one question to a separate Claude Code fork. The original agent does not receive it.
- `kitchen_session_read` requests the terminal screen. Use `scrollback` for earlier lines.
- `kitchen_session_cancel` requests an interrupt. It leaves the tab open.

For `ask`, `read` and `cancel`, save the returned `request` and `thread`. Get the answer from the inbox.
