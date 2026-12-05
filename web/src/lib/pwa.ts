import { useSyncExternalStore } from "react"

export interface PwaState {
  offline: boolean
  updateReady: boolean
}

interface PwaEnv {
  window?: Window
  navigator?: Navigator
  reload?: () => void
}

export interface Pwa {
  getState(): PwaState
  subscribe(fn: () => void): () => void
  watchConnection(): () => void
  register(url?: string): Promise<ServiceWorkerRegistration | null>
  applyUpdate(): void
}

export function createPwa(env: PwaEnv = {}): Pwa {
  const win = env.window ?? (typeof window === "undefined" ? undefined : window)
  const nav = env.navigator ?? win?.navigator
  const reload = env.reload ?? (() => win?.location.reload())
  const subs = new Set<() => void>()
  let state: PwaState = { offline: nav?.onLine === false, updateReady: false }
  let waiting: ServiceWorker | null = null
  let asked = false
  let reloading = false

  const set = (patch: Partial<PwaState>) => {
    const next = { ...state, ...patch }
    if (next.offline === state.offline && next.updateReady === state.updateReady) return
    state = next
    subs.forEach((fn) => fn())
  }

  const offer = (w: ServiceWorker) => {
    waiting = w
    set({ updateReady: true })
  }

  return {
    getState: () => state,
    subscribe(fn) {
      subs.add(fn)
      return () => subs.delete(fn)
    },
    watchConnection() {
      if (!win) return () => {}
      const on = () => set({ offline: false })
      const off = () => set({ offline: true })
      win.addEventListener("online", on)
      win.addEventListener("offline", off)
      set({ offline: nav?.onLine === false })
      return () => {
        win.removeEventListener("online", on)
        win.removeEventListener("offline", off)
      }
    },
    async register(url = "/sw.js") {
      const sw = nav?.serviceWorker
      if (!sw || typeof sw.register !== "function") return null
      try {
        const reg = await sw.register(url, { scope: "/" })
        // A worker that installs while another controls the page waits for the person to say when.
        const track = (w: ServiceWorker | null) => {
          if (!w) return
          const check = () => {
            if (w.state === "installed" && sw.controller) offer(w)
          }
          check()
          w.addEventListener("statechange", check)
        }
        if (reg.waiting && sw.controller) offer(reg.waiting)
        track(reg.installing)
        reg.addEventListener("updatefound", () => track(reg.installing))
        sw.addEventListener("controllerchange", () => {
          if (!asked || reloading) return
          reloading = true
          reload()
        })
        win?.document.addEventListener("visibilitychange", () => {
          if (win.document.visibilityState === "visible") reg.update().catch(() => {})
        })
        return reg
      } catch {
        return null
      }
    },
    applyUpdate() {
      if (!waiting) return
      asked = true
      waiting.postMessage({ type: "SKIP_WAITING" })
    },
  }
}

let shared: Pwa | null = null

export function pwa(): Pwa {
  shared ??= createPwa()
  return shared
}

export function startPwa(prod: boolean) {
  const p = pwa()
  p.watchConnection()
  if (prod) void p.register()
}

export function usePwa(): PwaState {
  const p = pwa()
  return useSyncExternalStore(p.subscribe, p.getState, p.getState)
}
