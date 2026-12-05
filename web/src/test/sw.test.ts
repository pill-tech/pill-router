import { describe, expect, test, vi } from "vitest"
import { isBypassed, strategyFor } from "../sw/strategy"
import { registerWorker, type FetchLikeEvent, type WaitEvent, type WorkerScope } from "../sw/worker"

const ORIGIN = "https://router.example"
const at = (path: string) => `${ORIGIN}${path}`

describe("service worker routing", () => {
  test("router, model and control endpoints are never handled", () => {
    for (const path of [
      "/api",
      "/api/accounts",
      "/api/auth/status",
      "/v1",
      "/v1/messages",
      "/v1/chat/completions",
      "/v1beta/models/gemini:generateContent",
      "/mcp",
      "/mcp/",
      "/oauth/token",
      "/healthz",
      "/.well-known/oauth-authorization-server",
    ]) {
      expect(isBypassed(path), path).toBe(true)
      expect(strategyFor({ method: "GET", url: at(path) }, ORIGIN), path).toBeNull()
      expect(strategyFor({ method: "GET", url: at(path), mode: "navigate" }, ORIGIN), `${path} navigate`).toBeNull()
    }
  })

  test("only same-origin, unauthenticated GETs are candidates", () => {
    for (const method of ["POST", "PUT", "PATCH", "DELETE", "HEAD"]) {
      expect(strategyFor({ method, url: at("/assets/index-abc.js") }, ORIGIN), method).toBeNull()
      expect(strategyFor({ method, url: at("/"), mode: "navigate" }, ORIGIN), method).toBeNull()
    }
    expect(strategyFor({ method: "GET", url: "https://cdn.example/assets/x.js" }, ORIGIN)).toBeNull()
    expect(strategyFor({ method: "GET", url: at("/assets/x.js"), headers: new Headers({ Authorization: "Bearer t" }) }, ORIGIN)).toBeNull()
    expect(strategyFor({ method: "GET", url: "not a url" }, ORIGIN)).toBeNull()
  })

  test("app shell files get their strategies", () => {
    expect(strategyFor({ method: "GET", url: at("/resets?demo=1"), mode: "navigate" }, ORIGIN)).toBe("navigate")
    expect(strategyFor({ method: "GET", url: at("/assets/index-abc.js") }, ORIGIN)).toBe("asset")
    expect(strategyFor({ method: "GET", url: at("/fonts/InstrumentSans-latin.woff2") }, ORIGIN)).toBe("asset")
    for (const path of ["/manifest.webmanifest", "/favicon.svg", "/apple-touch-icon.png", "/icon-512.png", "/icon-maskable-512.png", "/brand/pill-router-lockup-on-dark.svg"]) {
      expect(strategyFor({ method: "GET", url: at(path) }, ORIGIN), path).toBe("static")
    }
    expect(strategyFor({ method: "GET", url: at("/sw.js") }, ORIGIN)).toBeNull()
    expect(strategyFor({ method: "GET", url: at("/api-docs.json") }, ORIGIN)).toBeNull()
  })
})

class FakeCache {
  store = new Map<string, Response>()
  async add(req: Request) {
    this.store.set(req.url, new Response(`cached ${req.url}`, { headers: { "content-type": "text/html" } }))
  }
  async put(req: Request | string, res: Response) {
    this.store.set(typeof req === "string" ? req : req.url, res)
  }
  async match(req: Request | string) {
    return this.store.get(typeof req === "string" ? req : req.url)?.clone()
  }
}

function harness(fetchImpl: (req: Request) => Promise<Response>) {
  const caches = new Map<string, FakeCache>()
  const listeners: Record<string, (e: never) => void> = {}
  const scope = {
    location: { origin: ORIGIN },
    fetch: vi.fn(fetchImpl),
    skipWaiting: vi.fn(async () => {}),
    clients: { claim: vi.fn(async () => {}) },
    caches: {
      open: async (name: string) => {
        if (!caches.has(name)) caches.set(name, new FakeCache())
        return caches.get(name)!
      },
      keys: async () => [...caches.keys()],
      delete: async (name: string) => caches.delete(name),
      match: async (req: Request | string) => {
        for (const c of caches.values()) {
          const hit = await c.match(req)
          if (hit) return hit
        }
        return undefined
      },
    },
    addEventListener: (type: string, fn: (e: never) => void) => {
      listeners[type] = fn
    },
  }
  registerWorker(scope as unknown as WorkerScope, { version: "v2", precache: ["/", "/assets/index-abc.js", "/icon-192.png"] })
  const waits: Promise<unknown>[] = []
  const waitEvent = (): WaitEvent => ({ waitUntil: (p) => void waits.push(p) })
  const dispatch = (type: string, e: unknown) => (listeners[type] as (e: unknown) => void)(e)
  const fetchEvent = (input: string, init: RequestInit & { mode?: string } = {}) => {
    const request = new Request(at(input), { method: init.method, headers: init.headers, body: init.body })
    if (init.mode) Object.defineProperty(request, "mode", { value: init.mode })
    const respondWith = vi.fn()
    const e: FetchLikeEvent = { request, respondWith, ...waitEvent() }
    dispatch("fetch", e)
    return respondWith
  }
  return { scope, caches, waits, waitEvent, dispatch, fetchEvent }
}

describe("service worker", () => {
  test("never answers API, model or non-GET requests", () => {
    const h = harness(async () => new Response("net"))
    for (const [path, init] of [
      ["/api/accounts", {}],
      ["/api/auth/login", { method: "POST", body: "{}" }],
      ["/v1/chat/completions", { method: "POST", body: "{}" }],
      ["/v1/models", { headers: { authorization: "Bearer k" } }],
      ["/v1beta/models/gemini:generateContent", { method: "POST", body: "{}" }],
      ["/api/oauth/callback", { mode: "navigate" }],
      ["/mcp", { method: "POST", body: "{}" }],
      ["/assets/index-abc.js", { method: "POST", body: "{}" }],
    ] as const) {
      expect(h.fetchEvent(path, init as RequestInit), path).not.toHaveBeenCalled()
    }
    expect(h.scope.fetch).not.toHaveBeenCalled()
  })

  test("install keeps the shell and its files; activate drops old versions only", async () => {
    const h = harness(async () => new Response("net"))
    h.dispatch("install", h.waitEvent())
    await Promise.all(h.waits)
    const shell = h.caches.get("pill-router-shell-v2")!
    expect([...shell.store.keys()].sort()).toEqual([at("/"), at("/assets/index-abc.js"), at("/icon-192.png")])

    h.caches.set("pill-router-shell-v1", new FakeCache())
    h.caches.set("pill-router-runtime-v1", new FakeCache())
    h.caches.set("someone-else", new FakeCache())
    h.dispatch("activate", h.waitEvent())
    await Promise.all(h.waits)
    expect([...h.caches.keys()].sort()).toEqual(["pill-router-shell-v2", "someone-else"])
    expect(h.scope.clients.claim).toHaveBeenCalled()
  })

  test("offline navigations fall back to the cached shell", async () => {
    const h = harness(async () => {
      throw new TypeError("offline")
    })
    await (await h.scope.caches.open("pill-router-shell-v2")).put(at("/"), new Response("shell"))
    const respond = h.fetchEvent("/accounts?demo=1", { mode: "navigate" })
    expect(respond).toHaveBeenCalledOnce()
    const res = (await respond.mock.calls[0]![0]) as Response
    expect(await res.text()).toBe("shell")
  })

  test("online navigations refresh the cached shell", async () => {
    const h = harness(async () => new Response("fresh", { headers: { "content-type": "text/html; charset=utf-8" } }))
    const respond = h.fetchEvent("/resets", { mode: "navigate" })
    expect(await ((await respond.mock.calls[0]![0]) as Response).text()).toBe("fresh")
    await vi.waitFor(async () => expect(await (await h.scope.caches.open("pill-router-shell-v2")).match(at("/"))).toBeDefined())
  })

  test("hashed assets come from cache before the network", async () => {
    const h = harness(async () => new Response("net"))
    await (await h.scope.caches.open("pill-router-shell-v2")).put(at("/assets/index-abc.js"), new Response("cached"))
    const respond = h.fetchEvent("/assets/index-abc.js")
    expect(await ((await respond.mock.calls[0]![0]) as Response).text()).toBe("cached")
    expect(h.scope.fetch).not.toHaveBeenCalled()
  })

  test("SKIP_WAITING activates the waiting worker; other messages do nothing", () => {
    const h = harness(async () => new Response("net"))
    h.dispatch("message", { data: { type: "hello" } })
    h.dispatch("message", { data: null })
    expect(h.scope.skipWaiting).not.toHaveBeenCalled()
    h.dispatch("message", { data: { type: "SKIP_WAITING" } })
    expect(h.scope.skipWaiting).toHaveBeenCalledOnce()
  })
})
