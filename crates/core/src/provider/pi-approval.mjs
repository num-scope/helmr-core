// Loaded explicitly by Helmr. Only the four inspection tools can run unattended.
export default function (pi) {
  const inspect = new Set(["read", "grep", "find", "ls"])
  pi.on("tool_call", async (event, ctx) => {
    if (inspect.has(event.toolName)) return
    try {
      const details = JSON.stringify(event.input, null, 2)
      const approved = await ctx.ui.confirm("Pi · " + event.toolName, details, { signal: ctx.signal })
      if (approved === true && !ctx.signal?.aborted) return
    } catch {
      // A missing or interrupted dialog must never authorize a tool.
    }
    return { block: true, reason: "Helmr did not approve this tool call" }
  })
  pi.on("session_start", (_event, ctx) => {
    ctx.ui.notify("helmr:approval-ready")
  })
}
