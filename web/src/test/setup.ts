import "@testing-library/jest-dom/vitest"
import { AsyncLocalStorage } from "node:async_hooks"
import { afterEach, aroundEach } from "vitest"
import { cleanup, configure, getConfig } from "@testing-library/react"

// Vitest fails a test that runs out of time but cannot stop it: its code goes on, and would type and click in the
// page of the next test. So once a test has timed out, its next wait, click or key press throws instead.
const testSignal = new AsyncLocalStorage<AbortSignal>()
aroundEach((runTest, { signal }) => testSignal.run(signal, runTest))
const stopIfTimedOut = () => {
  if (testSignal.getStore()?.aborted) throw new Error("this test has already timed out")
}
const { asyncWrapper, eventWrapper } = getConfig()

configure({
  // How long `findBy…` and `waitFor` wait before they give up: the 1 s default, times 10 for a slow machine, plus room.
  // Well under `testTimeout` in vite.config.ts, so a wait that never ends still says what it waited for.
  asyncUtilTimeout: 15_000,
  asyncWrapper: async (cb) => {
    stopIfTimedOut()
    const result = await asyncWrapper(cb)
    stopIfTimedOut()
    return result
  },
  eventWrapper: (cb) => {
    stopIfTimedOut()
    return eventWrapper(cb)
  },
})

HTMLElement.prototype.showPopover = function () {}
HTMLElement.prototype.hidePopover = function () {}
Element.prototype.getAnimations = () => []
Element.prototype.scrollIntoView = function () {}
Element.prototype.checkVisibility = () => true
Element.prototype.getClientRects = () => [] as unknown as DOMRectList
document.elementFromPoint = () => null
document.elementsFromPoint = () => []
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
}
if (!HTMLDialogElement.prototype.showModal) {
  HTMLDialogElement.prototype.showModal = function (this: HTMLDialogElement) {
    this.setAttribute("open", "")
  }
  HTMLDialogElement.prototype.show = function (this: HTMLDialogElement) {
    this.setAttribute("open", "")
  }
  HTMLDialogElement.prototype.close = function (this: HTMLDialogElement) {
    this.removeAttribute("open")
  }
}
window.matchMedia ??= ((q: string) => ({
  matches: false,
  media: q,
  onchange: null,
  addListener() {},
  removeListener() {},
  addEventListener() {},
  removeEventListener() {},
  dispatchEvent: () => false,
})) as unknown as typeof window.matchMedia
document.head.append(Object.assign(document.createElement("style"), { textContent: "[popover] { display: block !important }" }))

afterEach(() => cleanup())
