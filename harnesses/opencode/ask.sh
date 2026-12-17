#!/bin/sh
# Answer one ⌘⇧A question (stdin) read-only with `opencode run` and the plan
# agent (it may not edit files); `--close` forgets the thread. Contract:
# docs/harnesses.md.
#
# A thread is an OpenCode session of its own: the first question forks the
# tab agent's session, so the answer has its context and model. Its id is
# kept in $KITCHEN_ASKS_DIR, where `kitchenctl __opencode-session` also looks
# so a thread is never taken for the tab's own session.

map="$KITCHEN_ASKS_DIR/$KITCHEN_ASK_THREAD.session"

if [ "$1" = "--close" ]; then
  [ -s "$map" ] && opencode session delete --standalone "$(cat "$map")" >/dev/null 2>&1
  rm -f "$map"
  exit 0
fi

set -- run --standalone --agent plan --format json
if [ -n "$KITCHEN_ASK_FOLLOW_UP" ]; then
  if [ ! -s "$map" ]; then
    echo "this thread's first question failed; ask again" >&2
    exit 1
  fi
  set -- "$@" --session "$(cat "$map")"
elif [ -n "$KITCHEN_ASK_FORK" ]; then
  set -- "$@" --session "$KITCHEN_ASK_FORK" --fork --archived
else
  set -- "$@" --archived
fi
if [ -n "$KITCHEN_ASK_MODEL" ]; then
  set -- "$@" -m "$KITCHEN_ASK_MODEL"
fi

question=$(cat)
opencode "$@" "$question" | kitchenctl __opencode-answer --save-session "$map"
