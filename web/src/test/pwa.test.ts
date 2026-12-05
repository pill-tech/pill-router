import { describe, expect, test, vi } from "vitest"
import { createPwa } from "../lib/pwa"

class FakeWorker extends EventTarget {
  state: ServiceWorkerState = "installing"
  postMessage = vi.fn()
  become(state: ServiceWorkerState) {
    this.state = state
    this.dispatchEvent(new Event("statechange"))
  }
}

function fakeServiceWorker({ controlled = true, waiting = null as FakeWorker | null } = {}) {
  const reg = Object.assign(new EventTarget(), { waiting, installing: null as FakeWorker | null, update: vi.fn(async () => {}) })
  const container = Object.assign(new EventTarget(), {
    controller: controlled ? ({} as ServiceWorker) : null,
    register: vi.fn(async () => reg),
  })
  return { reg, container }
}

function envWith(container: unknown, onLine = true) {
  const win = new EventTarget() as unknown as Window
  const document = Object.assign(new EventTarget(), { visibilityState: "visible" })
  Object.assign(win, { document, navigator: { onLine, serviceWorker: container } })
  const reload = vi.fn()
  return { win, reload, pwa: createPwa({ window: win, reload }) }
}

describe("PWA helper", () => {
  test("browsers without service workers, or that refuse one, keep working", async () => {
    expect(await createPwa({ navigator: {} as Navigator }).register()).toBeNull()
    expect(await createPwa({ navigator: { serviceWorker: { register: () => Promise.reject(new Error("blocked")) } } as unknown as Navigator }).register()).toBeNull()
    expect(await createPwa({ navigator: undefined, window: undefined }).register()).toBeNull()
  })

  test("registers the worker for the whole origin", async () => {
    const { container } = fakeServiceWorker()
    const { pwa } = envWith(container)
    await pwa.register()
    expect(container.register).toHaveBeenCalledWith("/sw.js", { scope: "/" })
  })

  test("a waiting worker offers an update and reloads only after the person asks", async () => {
    const waiting = new FakeWorker()
    waiting.state = "installed"
    const { container } = fakeServiceWorker({ waiting })
    const { pwa, reload } = envWith(container)
    const seen = vi.fn()
    pwa.subscribe(seen)
    await pwa.register()
    expect(pwa.getState().updateReady).toBe(true)
    expect(seen).toHaveBeenCalled()

    container.dispatchEvent(new Event("controllerchange"))
    expect(reload).not.toHaveBeenCalled()

    pwa.applyUpdate()
    expect(waiting.postMessage).toHaveBeenCalledWith({ type: "SKIP_WAITING" })
    container.dispatchEvent(new Event("controllerchange"))
    container.dispatchEvent(new Event("controllerchange"))
    expect(reload).toHaveBeenCalledOnce()
  })

  test("a worker found later offers an update once it finishes installing", async () => {
    const { reg, container } = fakeServiceWorker()
    const { pwa } = envWith(container)
    await pwa.register()
    const next = new FakeWorker()
    reg.installing = next
    reg.dispatchEvent(new Event("updatefound"))
    expect(pwa.getState().updateReady).toBe(false)
    next.become("installed")
    expect(pwa.getState().updateReady).toBe(true)
  })

  test("the first install on an uncontrolled page offers nothing and never reloads", async () => {
    const { reg, container } = fakeServiceWorker({ controlled: false })
    const { pwa, reload } = envWith(container)
    await pwa.register()
    const first = new FakeWorker()
    reg.installing = first
    reg.dispatchEvent(new Event("updatefound"))
    first.become("installed")
    container.dispatchEvent(new Event("controllerchange"))
    expect(pwa.getState().updateReady).toBe(false)
    expect(reload).not.toHaveBeenCalled()
    pwa.applyUpdate()
    expect(first.postMessage).not.toHaveBeenCalled()
  })

  test("tracks the connection", () => {
    const { pwa, win } = envWith(undefined, false)
    expect(pwa.getState().offline).toBe(true)
    const stop = pwa.watchConnection()
    win.dispatchEvent(new Event("online"))
    expect(pwa.getState().offline).toBe(false)
    win.dispatchEvent(new Event("offline"))
    expect(pwa.getState().offline).toBe(true)
    stop()
    win.dispatchEvent(new Event("online"))
    expect(pwa.getState().offline).toBe(true)
  })

  test("coming back to the app checks for a new version", async () => {
    const { reg, container } = fakeServiceWorker()
    const { pwa, win } = envWith(container)
    await pwa.register()
    win.document.dispatchEvent(new Event("visibilitychange"))
    expect(reg.update).toHaveBeenCalledOnce()
  })
})
