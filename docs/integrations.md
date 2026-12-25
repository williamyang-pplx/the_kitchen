# Optional integrations

The Kitchen starts with no plugins. Shells, worktrees, file diffs and the plan reviewer work independently.
Use `kitchenctl plugin list` to see local extensions. See [the plugin guide](plugins.md) to install one or create your own.

## GitHub review

Install the GitHub CLI (`gh`) on the Mac. Sign in to GitHub and check `gh auth status`.
The workspace must have a GitHub `origin`. The workspace host also needs Git access to that repository.

From the Kitchen source directory on the Mac, install the plugin if the destination is free:

```sh
mkdir -p ~/.kitchen/plugins
ln -s "$PWD/plugins/github" ~/.kitchen/plugins/github
kitchenctl plugin reload github
kitchenctl plugin list
```

Keep the source directory in place while the link points to it. To use a copy instead, see [plugin installation](plugins.md#quick-start).

1. Open a tab in the repository that contains the pull request (PR).
2. Press **⌘⇧P**. Paste a GitHub PR URL or `owner/repo#123` and press **Enter**.
3. Use **⌥J** / **⌥K** to move between files. Use `]c` / `[c` to move between hunks.
4. To return to your own changes, select `github.own_changes` in **⌘⇧P**.

The CLI equivalent is `kitchenctl viewer open-pr owner/repo#123`. A successful response means a handler received the link.
If the view does not open, check the app message and `kitchenctl plugin logs github` on the Mac.

A linked PR normally uses a detached sibling checkout named `<repo>-kitchen-pr-<number>`.
The tab's terminal stays in its own checkout. For an open PR, the viewer compares against its base branch.
For a closed or merged PR, the plugin uses the recorded base commit when available.

### Switch between PRs

Press **⌥S** or **⌘S**. Use `j` / `k` and **Enter** to select a view.
The menu includes PRs from `$KITCHEN_PRS_FILE`, PRs opened from links and the tab's worktree.
The plugin groups related PRs by stack. The yellow queue icon marks a PR in a merge queue.

For a stack, list one PR number or link per line in `$KITCHEN_PRS_FILE`, base first.
Add new PRs after creation. Remove PRs closed without a merge.
The selected tab preloads open PR views in the background. Kitchen keeps the file, cursor and folds for cached views.

### Review and post

| Action | Result |
|---|---|
| Open **Description** or **Comments** above the changed files | Show PR details or the conversation. **⌥K** from the first file goes to **Comments**. |
| `j` / `k`, **Enter**, `zo` / `zc`, `zR` / `zM` | Move between entries, expand or collapse one entry, or expand or collapse all entries. |
| **⌘M** in a file or on selected lines | Compose a review comment. On an existing thread, compose a reply. |
| **⌘M** on either PR page | Compose a comment on the PR conversation. |
| **⌘Enter** in the comment field | Post to GitHub. In the plan reviewer, this shortcut instead saves a local comment. |
| `x` / `u` on a review thread | Resolve or reopen the thread on GitHub. On an agent answer, `x` closes the answer. |
| `yy` on a thread or conversation entry | Copy its GitHub link. |
| Click the smiley or a reaction | Add or remove your reaction. |
| **⌘⇧L** | Add or remove a label. Current labels come first, then favorites, then other labels. |
| **⌘⇧O** | Open the PR in Google Chrome on the Mac. |

The file list shows reviewers, blocking checks, labels and unresolved thread counts.
The plugin refreshes the conversation every 15 seconds while visible and for five minutes after a post.
With a GitHub repository context, the renderer can send Markdown to `gh api markdown`. Kitchen uses a local renderer while offline.

For Atlantis, `\ap`, `\aa` and `\au` fill the comment field with plan, apply and unlock commands.
They do not post. Use **Ctrl-Space** to toggle suggestions. Use **Tab** or **Enter** to accept one.

For repositories without a custom ownership check or favorite labels, use these settings in `~/.kitchen/plugins.toml`:

```toml
[github]
owners_status = ""
favorite_labels = []
```

Run `kitchenctl plugin reload github` on the Mac. See [the manifest](../plugins/github/plugin.toml) for the defaults.

## Perplexity Slack helpers

These optional CLI commands require Claude Code and the official Slack plugin on the Mac.
They also require external helper modules. The Kitchen repository does not include these modules.
Fresh installs disable both commands. Installing Kitchen plugins does not enable them.

1. Sign in to the official Slack plugin in Claude Code on the Mac.
2. Set `dotfiles_local` to a trusted local checkout with the modules you use. See [dotfiles setup](harnesses.md#settingstoml) for its other effects.
3. Add only the top-level settings you need to `~/.kitchen/settings.toml` on the Mac.
4. Restart the app. Use matching versions of the app and CLI on all hosts.

| Command | Required module under `dotfiles_local` | Setting |
|---|---|---|
| `slack read-thread` | `skills/helpers/read-slack-thread/mod/hooks/register.js` | `slack_read_enabled = true` |
| `slack dm-self` | `skills/helpers/draft-slack-pr/mod/hooks/register.js` | `slack_self_user_id = "<your Slack member ID>"` |

Each setting applies to the Mac and all SSH hosts with an open workspace, including future hosts.
Closing the last workspace on a host stops new Slack requests from that host.
The Mac runs the command and returns the result through the relay.

### Read a thread

```sh
kitchenctl --json slack read-thread 'https://perplexityai.slack.com/archives/C01234567/p1700000000000000'
```

Replace the sample URL with a message or reply permalink. Quote the entire URL, including query parameters.
Only `perplexityai.slack.com` and `perplexity.enterprise.slack.com` are supported.
The result includes `channel_id`, `message_ts`, `content` and `complete`.
Only `complete: true` confirms all replies. `false` means partial results. `null` means unknown.

### Send a draft to yourself

```sh
kitchenctl --json slack dm-self < draft.md
```

The command accepts only message text on stdin, up to 5,000 characters. The signed-in user must match the pinned ID.
On success, the result contains `permalink`. If delivery is uncertain, inspect Slack before any retry.
To disable sends, remove `slack_self_user_id` and restart the app. The read setting is independent.

## Computer and Teammates

[Computer Dispatch](../plugins/computer-dispatch/README.md) starts tabs from a private Computer Project.
[Teammates](../plugins/teammates/PROTOCOL.md) connects through a broker. Both require separate installation and settings.
