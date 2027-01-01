import { ApiError, networkError } from "./errors"

export { ApiError }

/**
 * `?demo=1` runs the portal on its built-in demo; `?demo=workspace` on the demo's Workspace QA scenario,
 * `?demo=health` on its account-health QA scenario, `?demo=estimates` on its estimated Team quota QA scenario and
 * `?demo=grok` on its Grok connection QA scenario.
 */
export const DEMO_VALUES: readonly string[] = ["1", "workspace", "health", "estimates", "grok"]

export const isDemo = (() => {
  if (typeof window === "undefined") return false
  return DEMO_VALUES.includes(new URLSearchParams(window.location.search).get("demo") ?? "")
})()

type Method = "GET" | "POST" | "PUT" | "PATCH" | "DELETE"

const listeners = new Set<(notice?: string) => void>()
/** Called when the router says this session is over (a 401), with an optional reason to show. */
export function onUnauthorized(fn: (notice?: string) => void): () => void {
  listeners.add(fn)
  return () => listeners.delete(fn)
}

/** Ends the portal session on this tab, e.g. after a password change ended every session. */
export function requireSignIn(notice?: string) {
  listeners.forEach((fn) => fn(notice))
}

export interface RequestOptions {
  /** Cancels the request. An aborted request rejects with an `aborted` ApiError and never signals sign-in. */
  signal?: AbortSignal
}

const aborted = () => new ApiError(0, "aborted", "Request cancelled")

export async function api<T>(method: Method, path: string, body?: unknown, opts: RequestOptions = {}): Promise<T> {
  const { signal } = opts
  if (signal?.aborted) throw aborted()
  if (isDemo) {
    const { demoFetch } = await import("./demo")
    const data = await demoFetch<T>(method, path, body)
    if (signal?.aborted) throw aborted()
    return data
  }
  const headers: Record<string, string> = { Accept: "application/json" }
  if (method !== "GET") {
    headers["Content-Type"] = "application/json"
    headers["X-Pill-Router-CSRF"] = "1"
  }
  let res: Response
  try {
    res = await fetch(path, {
      method,
      headers,
      credentials: "same-origin",
      body: method === "GET" ? undefined : JSON.stringify(body ?? {}),
      ...(signal ? { signal } : {}),
    })
  } catch {
    if (signal?.aborted) throw aborted()
    throw networkError()
  }
  let text: string
  try {
    text = await res.text()
  } catch (e) {
    if (signal?.aborted) throw aborted()
    throw e
  }
  if (signal?.aborted) throw aborted()
  let data: unknown = null
  if (text) {
    try {
      data = JSON.parse(text)
    } catch {
      data = null
    }
  }
  if (!res.ok) {
    const err = (data as { error?: { type?: string; message?: string } } | null)?.error
    if (res.status === 401 && !path.startsWith("/api/auth/login")) listeners.forEach((fn) => fn())
    if (res.status === 405) throw new ApiError(405, "unsupported", "This router version doesn't support that yet")
    throw new ApiError(res.status, err?.type ?? "http_error", err?.message ?? `Request failed (${res.status})`, err)
  }
  return data as T
}

export const get = <T,>(path: string, opts?: RequestOptions) => api<T>("GET", path, undefined, opts)
export const post = <T,>(path: string, body?: unknown) => api<T>("POST", path, body)
export const put = <T,>(path: string, body?: unknown) => api<T>("PUT", path, body)
export const patch = <T,>(path: string, body?: unknown) => api<T>("PATCH", path, body)
export const del = <T,>(path: string) => api<T>("DELETE", path)

export function errorMessage(e: unknown): string {
  if (e instanceof ApiError) return e.message
  if (e instanceof Error) return e.message
  return "Something went wrong"
}
