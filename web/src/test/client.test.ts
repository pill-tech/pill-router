import { afterEach, describe, expect, test, vi } from "vitest"
import { get, onUnauthorized, post } from "../api/client"

afterEach(() => vi.unstubAllGlobals())

describe("client", () => {
  test("mutations carry the CSRF and JSON headers; reads don't", async () => {
    const seen: Array<{ method: string; headers: Record<string, string> }> = []
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_u: string, init: RequestInit) => {
        seen.push({ method: init.method ?? "GET", headers: init.headers as Record<string, string> })
        return new Response("{}", { status: 200 })
      })
    )
    await get("/api/overview")
    await post("/api/resets/policy", { auto_consume_enabled: false })
    expect(seen[0]!.headers["X-Pill-Router-CSRF"]).toBeUndefined()
    expect(seen[1]!.headers["X-Pill-Router-CSRF"]).toBe("1")
    expect(seen[1]!.headers["Content-Type"]).toBe("application/json")
  })

  test("errors surface the server message and a 401 signals sign-in", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ error: { type: "authentication_error", message: "sign in required" } }), { status: 401 }))
    )
    const hit = vi.fn()
    const off = onUnauthorized(hit)
    await expect(get("/api/overview")).rejects.toThrow("sign in required")
    expect(hit).toHaveBeenCalledOnce()
    off()
  })

  test("a network failure reads as unreachable", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => Promise.reject(new TypeError("Failed to fetch"))))
    await expect(get("/api/overview")).rejects.toThrow("Can't reach the router")
  })

  test("an unsupported method reads plainly", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("", { status: 405 })))
    await expect(post("/api/models/x")).rejects.toThrow("doesn't support that yet")
  })

  test("a signal reaches fetch; without one the request is unchanged", async () => {
    const inits: RequestInit[] = []
    vi.stubGlobal(
      "fetch",
      vi.fn(async (_u: string, init: RequestInit) => {
        inits.push(init)
        return new Response("{}", { status: 200 })
      })
    )
    const ctrl = new AbortController()
    await get("/api/overview", { signal: ctrl.signal })
    await get("/api/overview")
    expect(inits[0]!.signal).toBe(ctrl.signal)
    expect("signal" in inits[1]!).toBe(false)
  })

  test("an aborted request rejects as cancelled and never signals sign-in", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response(JSON.stringify({ error: { type: "authentication_error", message: "sign in required" } }), { status: 401 }))
    )
    const hit = vi.fn()
    const off = onUnauthorized(hit)
    const ctrl = new AbortController()
    const pending = get("/api/overview", { signal: ctrl.signal })
    ctrl.abort()
    await expect(pending).rejects.toMatchObject({ kind: "aborted" })
    await expect(get("/api/overview", { signal: ctrl.signal })).rejects.toMatchObject({ kind: "aborted" })
    expect(hit).not.toHaveBeenCalled()
    off()
  })

  test("a fetch that throws because it was aborted reads as cancelled, not unreachable", async () => {
    const ctrl = new AbortController()
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => {
        ctrl.abort()
        throw new DOMException("The operation was aborted.", "AbortError")
      })
    )
    await expect(get("/api/overview", { signal: ctrl.signal })).rejects.toMatchObject({ kind: "aborted" })
  })
})
