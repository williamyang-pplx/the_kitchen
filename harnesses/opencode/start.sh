#!/bin/sh
# Start OpenCode in a kitchen tab. Contract: docs/harnesses.md.
#
# --standalone gives the tab a server of its own: OpenCode's config variables
# are read by the server, and the shared background server would ignore ours.
set -e

tab_dir=$(dirname "$KITCHEN_PLAN_FILE")
mkdir -p "$tab_dir"
guide="$tab_dir/opencode-guide.md"
kitchenctl guide > "$guide" 2>/dev/null || : > "$guide"

# The kitchen plugin and guide, layered over the user's own config.
json_str() { printf '"%s"' "$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g')"; }
OPENCODE_CONFIG_CONTENT="{\"plugins\": [$(json_str "$KITCHEN_HARNESS_DIR/plugin")], \"instructions\": [$(json_str "$guide")]}"
export OPENCODE_CONFIG_CONTENT
# The kitchen's tabs are the tabs: OpenCode's own tab strip (on by default)
# would reopen every session it remembers for this folder. Layered over the
# user's cli.json, so OpenCode outside the kitchen keeps it.
export OPENCODE_CLI_CONFIG_CONTENT='{"tabs": {"mode": "off"}}'

set -- --standalone
if [ -n "$KITCHEN_RESUME" ]; then
  set -- "$@" --session "$KITCHEN_RESUME"
elif [ -n "$KITCHEN_CONTINUE" ]; then
  # `opencode --continue` takes the project's newest session, which may be a
  # sibling worktree's; take this worktree's instead.
  id=$(kitchenctl __opencode-session "$PWD" | cut -f1)
  [ -n "$id" ] && set -- "$@" --session "$id"
fi
if [ -n "$KITCHEN_PROMPT_FILE" ]; then
  first=$(cat "$KITCHEN_PROMPT_FILE")
  rm -f "$KITCHEN_PROMPT_FILE"
  set -- "$@" --prompt "$first"
fi
exec opencode "$@"
