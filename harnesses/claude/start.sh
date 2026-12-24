#!/bin/sh
# Start Claude Code in a kitchen tab. Contract: docs/harnesses.md.
set -e

# The hooks in settings.json keep their marker in the tab's own directory.
KITCHEN_TAB_DIR=$(dirname "$KITCHEN_PLAN_FILE")
export KITCHEN_TAB_DIR
# plansDirectory is relative to the worktree, where the plan reviewer looks.
# Tab ids are hex, so sed needs no escaping.
settings=$(sed "s|@PLANS_DIR@|.kitchen/tabs/$KITCHEN_TAB_ID/plans|" "$KITCHEN_HARNESS_DIR/settings.json")

set -- --settings "$settings"
if [ -n "$KITCHEN_RESUME" ]; then
  set -- "$@" --resume "$KITCHEN_RESUME"
elif [ -n "$KITCHEN_CONTINUE" ]; then
  set -- "$@" --continue
fi
if [ -n "$KITCHEN_PROMPT_FILE" ]; then
  first=$(cat "$KITCHEN_PROMPT_FILE")
  set -- "$@" "$first"
  claude "$@"
  rm -f "$KITCHEN_PROMPT_FILE"
else
  exec claude "$@"
fi
