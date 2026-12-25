# Teammates protocol

How Perplexity Teammates and Computer talk to the kitchen through a broker.
The kitchen side is this plugin. The broker is anything that serves the two
surfaces below: the node API for kitchens and an MCP endpoint for agents.
`broker/stub_broker.py` is a local one, for tests and trials.

Install [the optional plugin](../../docs/plugins.md#quick-start) on the Mac. See the [manifest](plugin.toml) for the broker settings.
The plugin publishes all tabs in each allowed workspace. This includes shell tabs.
New sessions use the Kitchen default harness. For transcript replies and forked questions, use Claude Code on the workspace host.
The plugin reads Claude transcripts directly. See the [connector agent guide](skill/SKILL.md).

```
teammate ──MCP──▶ broker ◀──long-poll── bridge.py ◀──stdio── init.lua ──kitchenctl──▶ kitchen
```

Nothing connects in to the mac: the bridge dials out. The broker keeps
every message until it is delivered, so a sleeping mac only delays work.

## Addresses

| address | what |
|---|---|
| `agent/<name>` | a teammate service, e.g. `agent/teammates` |
| `kitchen/<node>` | a kitchen, e.g. `kitchen/mac` |
| `kitchen/<node>/<workspace id>` | a workspace in it |
| `session/<id>` | a session: `s_<hex>` (started by an agent, id from the broker) or `t_<tab id>` (a tab opened by the user) |

A token maps to `agent/<name>` or to `kitchen/<node>`. MCP tools accept a
session as `session/<id>` or `<id>`.

## Envelope

Every message is one JSON object:

```json
{ "id": "msg_9d2c41a0", "thread": "thr_77a1", "seq": 14, "ts": "2026-12-08T17:02:11Z",
  "from": "agent/teammates", "to": "session/s_41c0", "kind": "send",
  "body": { "text": "Also add a retry test for the 429 case." },
  "reply_to": "agent/teammates", "idempotency_key": "tm-8f2-step3" }
```

- `id`: the broker assigns it for agents. A kitchen sends its own (client)
  id, and the broker keeps it.
- `thread`: one conversation. The broker assigns it on the first message;
  every reply carries it.
- `seq`: global and increasing, assigned by the broker. Inbox cursors use it.
- `ts`: UTC, `YYYY-MM-DDTHH:MM:SSZ`.
- `from`: an agent always posts as `agent/<name>`, from its token. A
  kitchen may post as `kitchen/<node>[/…]` or as `session/<id>` for a
  session of its own. Anything else is refused (403).
- `idempotency_key`: an agent's retry with the same key gets the first
  result. A kitchen's repeated `id` gets 409, which means "already have it".

Replies from a kitchen always set `to` and `thread`. Session events go to the
session's `reply_to` on its thread. Answers and errors go to the request's
`from` on the request's thread.

| kind | from → to | body |
|---|---|---|
| `start` | agent → `kitchen/<node>/<ws>` | `{session, prompt, title?, branch?, main_checkout?}` |
| `send` | agent → session | `{text, interrupt?}` |
| `ask` | agent → session | `{question}` |
| `read` | agent → session | `{scrollback?}` |
| `cancel` | agent → session | `{}` |
| `started` | session → reply_to | `{tab, worktree, branch, host}` |
| `state` | session → reply_to | `{state, screen?}`: `working`, `idle` or `needs-you` (with the screen) |
| `turn` | session → reply_to | `{text, prs}`: the agent's reply when its turn ended, and its PRs |
| `answer` | session → request's `from` | `{request, text}` for `ask`, `read` and `cancel` |
| `message` | session → agent | `{text}`: a kitchen agent wrote to the teammate |
| `error` | kitchen → request's `from` | `{request, error}` |
| `closed` | session → reply_to | `{}`: the tab was closed |

`start`: `branch` is an existing branch to check out (a new one is cut from
the default branch when it is absent). `main_checkout` runs the agent in the
workspace's main checkout instead of a new worktree. That agent has its
normal tools: it is not read-only. `branch` and `main_checkout` don't go
together.

## Node API (kitchen ↔ broker)

HTTPS, JSON bodies, `Authorization: Bearer <node token>`.

```
POST /v1/nodes/{node}/pull       {"wait_s": 25, "max": 50, "ack": ["msg_…"]} → {"messages": [Envelope]}
POST /v1/messages                Envelope            → {"id", "thread", "seq"}
PUT  /v1/nodes/{node}/directory  Directory           → {}
```

- `pull` first drops the acked ids, then returns messages for the node,
  waiting up to `wait_s` (at most 25) for one. Returned messages are leased
  for 120 s; a message not acked by then is returned again. A broker does not
  hand messages to a pull whose client has hung up, and if it cannot write a
  pull response it releases those leases at once.
- `messages` takes envelopes from the kitchen.
- `directory` replaces what the kitchen publishes: its workspaces, their
  sessions and the teammate skill.

```json
{ "node": "mac", "guide": {"version": "<sha256(text)[:12]>", "text": "<skill/SKILL.md>"},
  "workspaces": [{ "id": "ws_9b0", "name": "the_kitchen", "repo": "~/Documents/the_kitchen", "host": "local",
                   "sessions": [{ "session": "s_41c0", "tab": "a1b2", "title": "⇄ retry judge", "state": "idle",
                                  "branch": "feature/retry-judge", "origin": "agent/teammates", "access": "owner" },
                                { "session": "t_c3d4", "tab": "c3d4", "title": "relay sleep", "state": "working",
                                  "access": "read" }] }] }
```

`access` is `owner` (its `origin` agent may send to it: it started the
session, or the tab's agent wrote to that agent first), `shared` (the user
shared the tab: any agent may send) or `read` (ask and read only). The
broker shows `owner` as `read` to every agent but the origin.

Errors: 401 bad token, 403 a `from` the node doesn't own, 404 unknown path,
409 duplicate id (treat as success), 413 body over 1 MB, 5xx retry later.

## Agent API (teammate ↔ broker): MCP

Streamable HTTP at `POST /mcp`, `Authorization: Bearer <agent token>`, JSON
responses, no sessions (`Mcp-Session-Id` is not used). `initialize` echoes
the client's `protocolVersion` when it is one of `2025-06-18`,
`2025-03-26`, `2024-11-05`, and answers the newest otherwise.
Notifications get 202. `GET` and `DELETE` on `/mcp` get 405.

Every call returns within 20 s: Computer gives a connector call 60 s and an
MCP stream 30 s of silence. Work that takes longer is started by one call
and its result arrives in the inbox. Every result carries `guide_version`.
Bad arguments give a tool result with `isError`; an unknown tool gives
JSON-RPC error -32602.

| tool | arguments | result |
|---|---|---|
| `kitchen_guide` | | `{version, text}`: the teammate skill |
| `kitchen_directory` | | `{nodes: [{node, online, last_seen, workspaces}]}` |
| `kitchen_session_start` | `workspace, prompt, title?, branch?, main_checkout?, idempotency_key?` | `{session, thread, status: "queued"}` |
| `kitchen_session_send` | `session, text, thread?, interrupt?, idempotency_key?` | `{id, thread}` |
| `kitchen_session_ask` | `session, question` | `{request, thread}` |
| `kitchen_session_read` | `session, scrollback?` | `{request, thread}` |
| `kitchen_session_cancel` | `session` | `{request, thread}` |
| `kitchen_inbox` | `after_seq?, wait_s? (≤ 20), session?` | `{messages, next_seq}` |

`workspace` is an id or a name; a name that matches more than one
workspace is an error that lists them. `next_seq` is the largest `seq`
returned, or `after_seq` when nothing came.

## Delivery and ordering

- At least once, both ways. Kitchens drop envelope ids they have seen.
  Agents should skip ids they have handled and save `next_seq` only after
  handling.
- Messages for an offline kitchen wait in the broker. `kitchen_directory`
  shows `online: false` and when the kitchen was last seen. A `start` for a
  kitchen that never published a directory is refused: the workspace is
  unknown.
- A `send` waits in the kitchen until the session's agent has finished its
  turn. `interrupt: true` stops the turn first.

## Access

- `start` only in workspaces the kitchen publishes (its `workspaces`
  config).
- `send` and `cancel` only to a session the agent owns, or a shared one.
- `ask` and `read` on any published session.
- The kitchen checks all of this again, whatever the broker decided.

## Versioning

The paths carry `/v1`. The skill's version is the first 12 hex digits of
the SHA-256 of `skill/SKILL.md`, published by the kitchen in its directory.

## Trying it locally

Use the [hidden test recipe](../../docs/testing.md#recipe) through the `workspace new` step in a dedicated shell.
Use `--name the_kitchen` in place of `--name test`. Keep that shell open until the trial ends.
Copy `plugins/teammates` into `$KITCHEN_STATE_DIR/plugins/`.
Select Claude Code with `kitchenctl harness use claude`. This interactive trial requires an agent login.
For an offline test instead, run `python3 -m unittest discover -s plugins/teammates/tests` from the source root.

1. Pick two test tokens and write `auth.json`:
   `{"agents": {"agent-t": "teammates"}, "nodes": {"node-t": "mac"}}`.
2. In a separate terminal, run `python3 plugins/teammates/broker/stub_broker.py --port 8787 --auth auth.json`.
3. In the isolated app's `$KITCHEN_STATE_DIR/plugins.toml`, set:

   ```toml
   [teammates]
   broker_url = "http://127.0.0.1:8787"
   token_command = "echo node-t"
   workspaces = ["the_kitchen"]
   ```

4. Run `kitchenctl plugin reload teammates` in the isolated shell. Connect a test Claude Code client:
   `claude mcp add --transport http kitchen-stub http://localhost:8787/mcp --header "Authorization: Bearer agent-t"`.
5. Ask that Claude to read `kitchen_guide`, start a session that replies
   "pong", and watch `kitchen_inbox` for `started`, `state` and `turn`.
6. Try `kitchen_session_ask`, `read` and `cancel`; run `teammates.share` in
   one of your tabs (⌘⇧P) and send to it.
7. In a kitchen tab, write `.kitchen/tabs/<tab>/teammates/outbox/hi.md`
   (`to: agent/teammates`, `---`, a line of text) and run
   `kitchenctl plugin run teammates.send`. The `message` shows up in the
   inbox.
8. Stop the test broker and the isolated app. Remove the test connector from the test client.
