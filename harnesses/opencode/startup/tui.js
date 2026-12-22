// OpenCode can publish a temporary catalog before it loads the user's providers.
// Wait inside the tab's TUI, where we can check the actual selection.
import { readFile, unlink } from "node:fs/promises"
import { setTimeout as delay } from "node:timers/promises"

async function start(ctx, file, signal, markStarted) {
  const location = ctx.location ?? ctx.data.location.default()
  const docs = await ctx.client.config.get({ location }, { signal })
  const configs = docs.filter(d => d.type === "document").map(d => d.info)
  const agent = configs.findLast(c => c.default_agent)?.default_agent ?? "build"
  const target = configs.findLast(c => c.agents?.[agent]?.model)?.agents[agent].model
    ?? configs.findLast(c => c.model)?.model
  if (!target && !file) return
  if (!target) throw new Error("No default model configured in OpenCode")

  const text = file && await readFile(file, "utf8")
  for (;;) {
    signal.throwIfAborted()
    if (ctx.ui.router.current().type !== "home") {
      if (file) throw new Error("Tab left the start screen")
      return
    }
    const selected = ctx.ui.model.current()
    if (selected?.providerID !== target.providerID || selected.modelID !== target.model) {
      await delay(100, undefined, { signal })
      continue
    }
    // A saved picker variant takes precedence over the agent's default.
    if (target.variant && selected.variant !== target.variant && !ctx.ui.model.variant.set(target.variant)) {
      throw new Error(`Unavailable variant: ${target.variant}`)
    }
    markStarted()
    if (!file) return
    const model = { providerID: target.providerID, id: target.model, variant: target.variant ?? selected.variant }
    const session = await ctx.client.session.create({ location, agent, model })
    ctx.ui.router.navigate({ type: "session", sessionID: session.id })
    await ctx.client.session.prompt({ sessionID: session.id, text })
    await unlink(file)
    return
  }
}

export default {
  id: "kitchen-startup",
  setup(ctx) {
    // The harness files can be refreshed when another tab starts. A reload
    // can restart the wait but must never submit the same handoff twice.
    const [state, update] = ctx.storage.memory("startup", { initial: { started: false } })
    if (state.started) return
    const file = process.env.KITCHEN_PROMPT_FILE
    const controller = new AbortController()
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(30000)])
    start(ctx, file, signal, () => update(draft => { draft.started = true })).catch(error => {
      if (controller.signal.aborted && !state.started) return
      const message = signal.aborted && !state.started ? "Timed out waiting for the configured OpenCode model" : error.message
      ctx.ui.toast.show({ variant: "error", message: file ? `${message}. Prompt saved at ${file}` : message, duration: 15000 })
    })
    return () => controller.abort()
  },
}
