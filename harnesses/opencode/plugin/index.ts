// The kitchen's OpenCode plugin: reports the tab's agent state with
// `kitchenctl agent state working|idle|needs-you` and the session a revived
// tab resumes with `kitchenctl agent session <id>`. kitchenctl is first on
// PATH (`kitchenctl harness start` put it there); a failed report is ignored.
// See docs/harnesses.md.
import { spawn } from "node:child_process"

function report(...args: string[]) {
  try {
    const child = spawn("kitchenctl", args, { stdio: "ignore", detached: true })
    child.on("error", () => {})
    child.unref()
  } catch {}
}

const BUSY = "session.execution.started"
const DONE = ["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"]
const ASKS = ["permission.asked", "form.created"]
const ANSWERED = ["permission.replied", "form.replied", "form.cancelled"]

export default {
  id: "kitchen",
  setup: async (ctx: any) => {
    // Each session's root (the tab's own session; subagents have a parentID).
    const roots = new Map<string, string>()
    async function rootOf(id: string): Promise<string> {
      const known = roots.get(id)
      if (known) return known
      let root = id
      try {
        const s = await ctx.session.get({ sessionID: id })
        if (s?.parentID) root = await rootOf(s.parentID)
      } catch {}
      roots.set(id, root)
      return root
    }

    const running = new Set<string>() // roots taking a turn
    const busy = new Map<string, Set<string>>() // root → its subagents taking a turn
    const reported = new Set<string>() // roots whose id the kitchen has
    let first: string | undefined // the tab's root, for forms not tied to a session
    // Every report goes out: the kitchen's watcher also moves the tab's state.
    const set = (state: string) => report("agent", "state", state)
    const settle = (root: string) => {
      if (!running.has(root) && !busy.get(root)?.size) set("idle")
    }

    async function onEvent(e: any) {
      const type: string = e.type
      if (type !== BUSY && !DONE.includes(type) && !ASKS.includes(type) && !ANSWERED.includes(type)) return
      let sid: string | undefined = e.data?.sessionID ?? e.data?.form?.sessionID
      if (!sid || sid === "global") sid = first
      if (!sid) return
      const root = await rootOf(sid)
      first ??= root
      if (ASKS.includes(type)) {
        // A subagent's prompt blocks the turn too.
        set("needs-you")
      } else if (ANSWERED.includes(type)) {
        set("working")
      } else if (type === BUSY) {
        const quiet = running.has(root) || !!busy.get(root)?.size
        if (root === sid) running.add(root)
        else busy.set(root, (busy.get(root) ?? new Set()).add(sid))
        if (!reported.has(root)) {
          reported.add(root)
          report("agent", "session", root)
        }
        if (!quiet) set("working")
      } else {
        if (root === sid) running.delete(root)
        else busy.get(root)?.delete(sid)
        settle(root)
      }
    }

    // In the background: setup must return for OpenCode to go on.
    ;(async () => {
      for await (const e of ctx.event.subscribe()) {
        try {
          await onEvent(e)
        } catch {}
      }
    })()
  },
}
