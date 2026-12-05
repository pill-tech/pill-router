import { strategyFor } from "./strategy"

export interface WaitEvent {
  waitUntil(p: Promise<unknown>): void
}

export interface FetchLikeEvent extends WaitEvent {
  request: Request
  respondWith(r: Response | Promise<Response>): void
}

export interface WorkerScope {
  location: { origin: string }
  caches: CacheStorage
  fetch: typeof fetch
  skipWaiting(): Promise<void>
  clients: { claim(): Promise<void> }
  addEventListener(type: "install" | "activate", fn: (e: WaitEvent) => void): void
  addEventListener(type: "fetch", fn: (e: FetchLikeEvent) => void): void
  addEventListener(type: "message", fn: (e: { data: unknown }) => void): void
}

export interface WorkerConfig {
  version: string
  precache: string[]
  /** How long a navigation waits on the network before a cached shell answers instead. */
  navTimeoutMs?: number
}

const PREFIX = "pill-router-"

export function registerWorker(scope: WorkerScope, cfg: WorkerConfig) {
  const shell = `${PREFIX}shell-${cfg.version}`
  const runtime = `${PREFIX}runtime-${cfg.version}`
  const abs = (u: string) => new URL(u, scope.location.origin).href
  const shellUrl = abs("/")
  const navTimeoutMs = cfg.navTimeoutMs ?? 4000

  const keep = (res: Response | undefined): res is Response => !!res && res.ok && (res.type === "basic" || res.type === "default")

  scope.addEventListener("install", (e) => {
    e.waitUntil(
      scope.caches.open(shell).then(async (cache) => {
        // The shell must land; the rest is best-effort so one missing icon can't block an install.
        await cache.add(new Request(shellUrl, { cache: "reload" }))
        await Promise.allSettled(
          cfg.precache.map(abs).filter((u) => u !== shellUrl).map((u) => cache.add(new Request(u, { cache: "reload" })))
        )
      })
    )
  })

  scope.addEventListener("activate", (e) => {
    e.waitUntil(
      scope.caches
        .keys()
        .then((keys) => Promise.all(keys.filter((k) => k.startsWith(PREFIX) && k !== shell && k !== runtime).map((k) => scope.caches.delete(k))))
        .then(() => scope.clients.claim())
    )
  })

  scope.addEventListener("message", (e) => {
    const data = e.data as { type?: unknown } | null
    if (data && data.type === "SKIP_WAITING") void scope.skipWaiting()
  })

  async function cacheFirst(req: Request): Promise<Response> {
    const hit = await scope.caches.match(req, { ignoreVary: true }).catch(() => undefined)
    if (hit) return hit
    const res = await scope.fetch(req)
    if (keep(res)) {
      const copy = res.clone()
      void scope.caches
        .open(runtime)
        .then((c) => c.put(req, copy))
        .catch(() => undefined)
    }
    return res
  }

  const isShell = (res: Response) => keep(res) && res.status === 200 && (res.headers.get("content-type") ?? "").includes("text/html")

  async function cachedShell(): Promise<Response | undefined> {
    return scope.caches
      .open(shell)
      .then((c) => c.match(shellUrl))
      .catch(() => undefined)
  }

  async function networkFirstShell(req: Request, e: WaitEvent): Promise<Response> {
    let save: Promise<void> | undefined
    const net = scope.fetch(req).then((res) => {
      if (isShell(res)) {
        const copy = res.clone()
        save = scope.caches
          .open(shell)
          .then((c) => c.put(shellUrl, copy))
          .catch(() => undefined)
      }
      return res
    })
    // Keep the shell refresh alive even when a cached copy answers first,
    // without letting a failed cache write turn an online navigation into an error.
    e.waitUntil(net.then(() => save).catch(() => undefined))
    let timer: ReturnType<typeof setTimeout> | undefined
    const slow = new Promise<"timeout">((resolve) => {
      timer = setTimeout(() => resolve("timeout"), navTimeoutMs)
    })
    try {
      const first = await Promise.race([net, slow])
      if (first !== "timeout") {
        if (first.status >= 500) return (await cachedShell()) ?? first
        return first
      }
      // A slow network on a phone: answer from the cached shell if there is one, else keep waiting.
      const cached = await cachedShell()
      if (cached) return cached
      const res = await net
      if (res.status >= 500) return (await cachedShell()) ?? res
      return res
    } catch {
      return (await cachedShell()) ?? Response.error()
    } finally {
      clearTimeout(timer)
    }
  }

  async function staleWhileRevalidate(req: Request, e: WaitEvent): Promise<Response> {
    // Icons, logos and the manifest live in the shell cache; revalidating overwrites that same copy.
    const cache = await scope.caches.open(shell).catch(() => undefined)
    const cached = await cache?.match(req, { ignoreVary: true }).catch(() => undefined)
    const fresh = scope
      .fetch(req)
      .then(async (res) => {
        if (keep(res) && cache) await cache.put(req, res.clone()).catch(() => undefined)
        return res
      })
      .catch(() => undefined)
    e.waitUntil(fresh)
    return cached ?? (await fresh) ?? Response.error()
  }

  scope.addEventListener("fetch", (e) => {
    const s = strategyFor(e.request, scope.location.origin)
    if (s === null) return
    if (s === "asset") e.respondWith(cacheFirst(e.request))
    else if (s === "navigate") e.respondWith(networkFirstShell(e.request, e))
    else e.respondWith(staleWhileRevalidate(e.request, e))
  })
}
