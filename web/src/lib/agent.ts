import { agentTools, createAgent, registerTools, type AgentAction } from "@ui-sdk/react/agent"

type Agent = ReturnType<typeof createAgent>

interface ModelContextTool {
  name: string
  description: string
  inputSchema: unknown
  annotations?: Record<string, boolean>
  execute: (input: unknown) => Promise<unknown>
}

interface ModelContext {
  registerTool: (tool: ModelContextTool, options?: { signal?: AbortSignal }) => unknown
  unregisterTool?: (name: string) => unknown
}

/** Steps on `data-agent-confirm` controls (spend, delete, revoke) need the person at the screen. */
export function askPerson(step: AgentAction): boolean {
  if (!step.confirm) return true
  if (typeof window === "undefined" || typeof window.confirm !== "function") return false
  return window.confirm(`An agent wants to: ${step.confirm}. Allow?`)
}

let bridge: Agent | null = null

/** The page's one agent bridge, created on first use in the browser. */
export function portalAgent(): Agent {
  bridge ??= createAgent({ allow: askPerson })
  return bridge
}

/**
 * Exposes the bridge's snapshot, act and query tools to a browser agent over WebMCP. ui-sdk registers
 * on `document.modelContext`; browsers that ship `navigator.modelContext` get the same tools here.
 * The bridge's own `allow` already asks the person, so WebMCP passes every step through to it.
 * Returns a teardown that unregisters everything.
 */
export function connectWebMcp(agent: Agent = portalAgent()): () => void {
  if (typeof window === "undefined") return () => {}
  const doc = (document as Document & { modelContext?: ModelContext }).modelContext
  if (doc) return registerTools(agent, { allow: () => true })

  const nav = (navigator as Navigator & { modelContext?: ModelContext }).modelContext
  if (!nav || typeof nav.registerTool !== "function") return () => {}
  const controller = new AbortController()
  const run: Record<string, (input: unknown) => unknown> = {
    snapshot: () => agent.snapshot(),
    act: (input) => agent.act(input as Parameters<Agent["act"]>[0]),
    query: (input) => agent.query(input as Parameters<Agent["query"]>[0]),
  }
  const names: string[] = []
  for (const tool of agentTools) {
    const call = run[tool.name]
    if (!call) continue
    names.push(tool.name)
    try {
      const r = nav.registerTool(
        {
          ...tool,
          annotations: { readOnlyHint: tool.name === "snapshot", untrustedContentHint: true, consequentialHint: tool.name === "act" },
          execute: async (input) => {
            try {
              return await call(input)
            } catch (e) {
              const message = e instanceof Error ? e.message : String(e)
              return tool.name === "act" ? { ok: false, error: { step: 0, message } } : { error: message }
            }
          },
        },
        { signal: controller.signal }
      )
      if (r && typeof (r as Promise<unknown>).catch === "function") (r as Promise<unknown>).catch(() => {})
    } catch {
      // A browser that refuses registration leaves the page working as before.
    }
  }
  return () => {
    controller.abort()
    for (const n of names) {
      try {
        nav.unregisterTool?.(n)
      } catch {
        // Already gone.
      }
    }
  }
}
