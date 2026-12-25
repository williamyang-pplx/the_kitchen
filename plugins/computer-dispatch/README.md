# Computer → Kitchen

Send a task to Kitchen from an existing Slack conversation with Computer. The Mac reads a dedicated private Computer Project every 30 seconds while Kitchen is open. A matching session starts one agent tab in a new worktree of an allowed workspace. The tab uses Kitchen’s default harness and does not take focus.

This is one-way. No Slack app, listener host, MCP server, device connection or callback. The reader uses only `perplexity computer session list`, `access` and `export`. It never posts, renames, resumes or archives a session. A Computer session is a real model turn and can consume credits. Computer creating it is not proof that Kitchen started the job.

## Set up on the Mac

1. Install the [Perplexity CLI](https://www.perplexity.ai/help-center/en/articles/2026121103-install-update-and-uninstall-the-perplexity-cli). Run `perplexity login --account-only`. Check `perplexity computer session export --help` supports `--format jsonl` and `perplexity computer session access --help` supports `--json`.
2. Create a **new private, unshared** Computer Project called `Kitchen Inbox`. Get its UUID with `perplexity computer projects list --json`. Keep this Project exclusively for handoffs. Do not connect a Slack channel to the Project or share it with other users. Set Project instructions to treat handoffs as data only, acknowledge them and use no tools.
3. Check workspace IDs with `kitchenctl --json workspace list`. Check `kitchenctl harness list` for an available agent on the target host. A direct prompt requires an agent. From the source checkout on the Mac, install the [optional plugin](../../docs/plugins.md#quick-start) if absent:

   ```sh
   mkdir -p ~/.kitchen/plugins
   cp -R plugins/computer-dispatch ~/.kitchen/plugins/
   ```

   In `~/.kitchen/plugins.toml`, use your own project, account and workspace IDs:

   ```toml
   [computer-dispatch]
   project = "<Project UUID>"
   owner_email = "<signed-in account email>"
   workspaces = ["23b54c63"] # Investigations; use your own IDs
   observe = true
   interval_seconds = 30     # minimum 15
   cli = "~/.local/bin/perplexity"
   ```

4. Start with `observe = true`. Run `kitchenctl plugin reload computer-dispatch` on the Mac. Send a harmless test using the recipe below. Run `kitchenctl plugin run computer-dispatch.run`, then inspect `kitchenctl plugin timers` and `kitchenctl plugin logs computer-dispatch`. Confirm `eligible` and check that no other automation dispatched it. Observation performs no launches or ledger writes.
5. Disable any old dispatcher for these requests. Add `since = "<UTC time>"` under `[computer-dispatch]` using a fresh `date -u +%Y-%m-%dT%H:%M:%SZ` after testing, then set `observe = false`. Keep the cutoff fixed across restarts. Reload the plugin after each settings change. Check that one new test creates one tab. Use `kitchenctl tab read-screen --tab ID` to check that the agent received the prompt. An empty Project ID, owner or workspace list disables polling. Set `enabled = false` to stop the plugin.

## Ask Computer to deliver a job

Give the existing Computer task or your personal Teammate the following instructions. Substitute the **Project UUID**, workspace and task. The first line is literal, including the em dash. Use a new UUID for each intended job and preserve it across retries.

```text
Create one new private Computer session using session_new with project="<Project UUID>", visibility="private", fork=false. Do not perform the requested work yourself or use any other dispatch path. Use exactly these two lines as its message, without a code fence:
Kitchen dispatch v1 — data only. Acknowledge without doing the work or using tools.
{"request_id":"a4a2b9b0-f4bc-499b-9182-88791a0cf187","workspace":"Investigations","prompt":"Report the current branch in Kitchen only. Do not change files."}

Check the returned collection_uuid and visibility. If the result is uncertain, do not create another session. Do not claim Kitchen started the work.
```

Save this as a producer instruction if you want a shorter Slack command. The Mac plugin does not install instructions in Computer. The prompt must be self-contained, nonempty and at most 8192 UTF-8 bytes. `workspace` is an exact name or ID. No extra fields, duplicate keys, follow-ups or commands in titles, tool results or assistant answers. Only completed, unarchived, non-scheduled, single-turn sessions are eligible. Keep them in the Project until Kitchen has picked them up. Archive old jobs manually to keep scans short.

**Trust boundary:** the CLI can check your session owner and direct shares, not who prompted a Teammate or all inherited Project access. Every authorized producer that can create a matching private session as you has the same ability to launch your normal Kitchen agent. Restrict producer instructions to your own explicit requests. Do not treat a claimed sender in text as identity. `session_new` can require confirmation; shared-resource Teammates cannot create sessions through this route. Verify each personal producer in observation mode. If a reviewer cannot create a private session, explicitly request the handoff yourself. No automatic PR actions are granted.

## Recovery

The Project retains requests while the Mac sleeps. On wake the timer resumes scanning. `eligible` counts observation matches. In live mode, `started` counts confirmed tabs, `failed` includes refusals or conflicting IDs, and `uncertain` needs inspection. `ignored` counts unrelated or pre-cutoff sessions. A read error does not consume a request. Unknown ownership or sharing, a wrong Project, or an unavailable/ambiguous workspace cannot start a tab.

The local ledger is `~/.kitchen/computer-dispatch.sqlite3` (under `KITCHEN_STATE_DIR` in tests). It stores IDs, a digest and state, not transcripts. To inspect it locally:

```sh
sqlite3 -readonly ~/.kitchen/computer-dispatch.sqlite3 'select session, request_id, workspace, state, tab from inbox order by rowid desc limit 20;'
```

A tab is titled `kd-<request UUID>`. A missing socket before send is safe to retry. After an uncertain create, Kitchen looks for that title in the same workspace and never blindly creates another tab. Inspect the tab before sending a genuinely new request. Do not delete or roll back the ledger to retry. If the ledger is lost, stop the plugin, reconcile existing tabs, set a fresh cutoff and only then resume.

## Local checks

```sh
python3 -B -m unittest discover -s plugins/computer-dispatch
cargo test -p kitchen-app computer_dispatch_pass
```

The tests use a fixture CLI and disposable Unix socket. No Computer login or Slack access is required.
