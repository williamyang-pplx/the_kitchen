#!/bin/sh
# Print "<session id>\t" of the OpenCode session in $KITCHEN_WORKTREE,
# preferring $KITCHEN_SESSION; nothing if there is none. A fork keeps its
# session's model, so no model is printed. Contract: docs/harnesses.md.
exec kitchenctl __opencode-session "$KITCHEN_WORKTREE" ${KITCHEN_SESSION:+"$KITCHEN_SESSION"}
