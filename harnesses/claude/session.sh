#!/bin/sh
# Print "<session id>\t<model>" of the Claude Code session in $KITCHEN_WORKTREE,
# preferring $KITCHEN_SESSION; nothing if there is none. Contract: docs/harnesses.md.
exec kitchenctl __claude-session "$KITCHEN_WORKTREE" ${KITCHEN_SESSION:+"$KITCHEN_SESSION"}
