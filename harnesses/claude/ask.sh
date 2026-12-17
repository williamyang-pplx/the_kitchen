#!/bin/sh
# Answer one ⌘⇧A question (stdin) read-only with `claude -p`; `--close` forgets
# the thread. Contract: docs/harnesses.md.
#
# A thread is a Claude Code session of its own: the first question forks the
# tab agent's session, so the answer has its context, model and tools.
# Threads are kept in the project "-kitchen-asks", out of the worktree's
# sessions, so the worktree's newest session stays the agent's (`--continue`).
# `--resume <id>` finds a session in any project.

asks="$HOME/.claude/projects/-kitchen-asks"
t="$KITCHEN_ASK_THREAD"

if [ "$1" = "--close" ]; then
  rm -rf "$asks/$t.jsonl" "$asks/$t"
  exit 0
fi

set -- -p --output-format text --disallowedTools "Edit Write NotebookEdit"
if [ -n "$KITCHEN_ASK_FOLLOW_UP" ]; then
  set -- "$@" --resume "$t"
elif [ -n "$KITCHEN_ASK_FORK" ]; then
  set -- "$@" --resume "$KITCHEN_ASK_FORK" --fork-session --session-id "$t"
else
  set -- "$@" --session-id "$t"
fi
if [ -n "$KITCHEN_ASK_MODEL" ]; then
  set -- "$@" --model "$KITCHEN_ASK_MODEL"
fi

claude "$@"
status=$?

if [ -z "$KITCHEN_ASK_FOLLOW_UP" ]; then
  # A failed first question may still have started the session. Move its
  # transcript (and its folder of subagent and tool output) out of the
  # project it was created in, and drop threads idle for a week.
  mkdir -p "$asks"
  for f in "$HOME"/.claude/projects/*/"$t".jsonl "$HOME"/.claude/projects/*/"$t"; do
    [ -e "$f" ] && [ "${f%/*}" != "$asks" ] && mv "$f" "$asks"/
  done
  find "$asks" -mindepth 1 -maxdepth 1 -mtime +7 -exec rm -rf {} +
fi
exit $status
