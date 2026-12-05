export type Strategy = "asset" | "navigate" | "static"

export interface RequestLike {
  method: string
  url: string
  mode?: string
  headers?: { has(name: string): boolean }
}

// Router, model and control endpoints always go straight to the network: never cached, never answered by the worker.
const BYPASS = ["/api", "/v1", "/v1beta", "/mcp", "/acp", "/oauth", "/healthz", "/.well-known"]

const STATIC = /^\/(?:manifest\.webmanifest|favicon\.svg|favicon\.ico|favicon-\d+x\d+\.png|apple-touch-icon\.png|icon-[\w-]+\.png|brand\/[\w.-]+\.svg)$/

export function isBypassed(pathname: string): boolean {
  return BYPASS.some((p) => pathname === p || pathname.startsWith(`${p}/`))
}

export function strategyFor(req: RequestLike, origin: string): Strategy | null {
  if (req.method !== "GET") return null
  let url: URL
  try {
    url = new URL(req.url)
  } catch {
    return null
  }
  if (url.origin !== origin) return null
  if (isBypassed(url.pathname)) return null
  if (req.headers?.has("authorization")) return null
  if (req.mode === "navigate") return "navigate"
  if (url.pathname.startsWith("/assets/") || url.pathname.startsWith("/fonts/")) return "asset"
  if (STATIC.test(url.pathname)) return "static"
  return null
}
