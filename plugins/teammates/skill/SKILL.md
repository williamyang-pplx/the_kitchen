---
name: kitchen
description: Start, message, read and question Claude Code sessions in William's kitchen (his mac and devboxes) through the kitchen MCP connector, and watch for their replies with a heartbeat monitor.
---

# Working with William's kitchen

The kitchen is William's workspace manager. A kitchen session is a Claude
Code agent working in its own git worktree and branch, on his mac or on one
of his devboxes, with his logins. You reach sessions only through the
kitchen connector's `kitchen_*` tools.

## Before anything: is this guide current?

Every tool result has `guide_version`. Note the version you built your
monitor from. When a result shows a different one, call `kitchen_guide`,
read the new text, and rebuild your monitor from it.

## Find a workspace and a session

Call `kitchen_directory`. It lists each kitchen (`node`), whether it is
`online`, its workspaces and their sessions. Use workspace and session ids
after the first lookup; names can be ambiguous.

`online: false` is normal: William's mac sleeps. Requests to it wait and
run when it wakes.

Each session has an `access`:

- `owner`: you started it (or its agent wrote to you first). You may send to it.
- `shared`: William shared it. You may send to it.
- `read`: you may only ask and read.

## Start work

Call `kitchen_session_start` with the workspace, a prompt that says all the
agent needs, and an `idempotency_key` you make up. If the call fails or
times out, call it again with the same key: you get the same session, never
two. Save the `session` and `thread` it returns.

- `branch` checks out an existing branch. Leave it out for a new branch.
- `main_checkout: true` runs the agent in the workspace's main checkout. It
  can still edit files there. Use it only for questions about the repo.

## Watch for replies: build a heartbeat monitor

Nothing is pushed to you. Set up a heartbeat (every 5 minutes is a good
default) that does this:

1. Call `kitchen_inbox(after_seq=<saved next_seq>, wait_s=15)`. Start at 0.
2. For each message, skip it if you handled its `id` before (delivery is at
   least once). Otherwise handle it by `kind`:
   - `started`: the session has a tab, worktree and branch.
   - `state`: `working`, `idle` or `needs-you`. `needs-you` means William
     must act (a permission prompt, a plan to approve). Tell him; do not
     try to answer it.
   - `turn`: the agent finished a turn. `body.text` is its reply and
     `body.prs` its pull requests. Decide whether to send a follow-up.
   - `answer`: the result of your `ask`, `read` or `cancel`. `body.request`
     is the `request` id that call returned.
   - `message`: a kitchen agent is asking you something. Reply with
     `kitchen_session_send(session=<the message's from>, thread=<its thread>, text=…)`.
   - `error`: a request failed. `body.request` names it, `body.error` says why.
   - `closed`: William closed the session's tab. Stop sending to it.
3. Save `next_seq` only after you handled every message.
4. If `guide_version` changed, re-read this guide.

## Talk to a running session

- `kitchen_session_send`: a message to the agent. It waits until the agent
  finishes its current turn. `interrupt: true` stops the turn first.
- `kitchen_session_ask`: a question answered by a read-only copy of the
  session. The agent itself never sees it, and nothing changes.
- `kitchen_session_read`: the session's terminal screen.
- `kitchen_session_cancel`: stops the agent's current turn. The tab stays.

## Rules

- Sessions run with William's logins and code. Never send secrets.
- William's own tabs are read-only unless he shares them, or their agent
  wrote to you first.
- One question per `ask`.
- A `needs-you` session waits for William. Tell him; don't push it.

## Limits

- Every call returns within 20 seconds. Never loop inside one call: answers
  arrive in the inbox, and your heartbeat picks them up.
- The mac may be offline for hours. That is not a failure; requests wait.
