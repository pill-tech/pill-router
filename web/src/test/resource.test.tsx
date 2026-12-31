import { act, configure, getConfig, render, renderHook, screen } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { onUnauthorized } from "../api/client"
import { CopyButton } from "../components/ui"
import { useResource } from "../lib/resource"

// Every state setter in the portal's own code counts here, so a test can prove that nothing
// writes state once a component is gone (the write that crashed CI after jsdom teardown).
const updates = vi.hoisted(() => ({ count: 0 }))
vi.mock("react", async (importOriginal) => {
  const React = await importOriginal<typeof import("react")>()
  const useState = ((init?: unknown) => {
    const [value, set] = React.useState(init)
    const counted = React.useCallback(
      (next: unknown) => {
        updates.count++
        set(next)
      },
      [set]
    )
    return [value, counted]
  }) as unknown as typeof React.useState
  return { ...React, default: { ...React, useState }, useState }
})

interface Pending {
  url: string
  signal: AbortSignal | undefined
  resolve: (r: Response) => void
  reject: (e: unknown) => void
}

/** A fetch whose replies the test settles by hand. Like the demo stub, it ignores abort. */
function pendingFetch(): Pending[] {
  const reqs: Pending[] = []
  vi.stubGlobal(
    "fetch",
    vi.fn(
      (input: RequestInfo | URL, init?: RequestInit) =>
        new Promise<Response>((resolve, reject) => {
          reqs.push({ url: String(input), signal: init?.signal ?? undefined, resolve, reject })
        })
    )
  )
  return reqs
}

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
const fail = (status: number) => json({ error: { type: "api_error", message: "boom" } }, status)
/** Let every promise chain hanging off a settled reply run to the end. */
const settle = async () => {
  for (let i = 0; i < 3; i++) await new Promise((r) => setTimeout(r, 0))
}

beforeEach(() => {
  updates.count = 0
})
afterEach(() => {
  vi.unstubAllGlobals()
})

describe("useResource", () => {
  test("a reply while mounted lands", async () => {
    const reqs = pendingFetch()
    const { result } = renderHook(() => useResource<{ n: number }>("/api/a"))
    expect(result.current.loading).toBe(true)
    const before = updates.count
    await act(async () => {
      reqs[0]!.resolve(json({ n: 1 }))
      await settle()
    })
    expect(updates.count).toBeGreaterThan(before)
    expect(result.current).toMatchObject({ data: { n: 1 }, loading: false, error: undefined })
  })

  test("a reply that lands after unmount is dropped and its request aborted", async () => {
    const reqs = pendingFetch()
    const { unmount } = renderHook(() => useResource<{ n: number }>("/api/a"))
    unmount()
    expect(reqs[0]!.signal?.aborted).toBe(true)
    const before = updates.count
    reqs[0]!.resolve(json({ n: 1 }))
    await settle()
    expect(updates.count).toBe(before)
  })

  test("an error reply after unmount is dropped", async () => {
    const reqs = pendingFetch()
    const { unmount } = renderHook(() => useResource("/api/a"))
    unmount()
    const before = updates.count
    reqs[0]!.resolve(fail(500))
    await settle()
    expect(updates.count).toBe(before)
  })

  test("a network failure after unmount is dropped", async () => {
    const reqs = pendingFetch()
    const { unmount } = renderHook(() => useResource("/api/a"))
    unmount()
    const before = updates.count
    reqs[0]!.reject(new TypeError("Failed to fetch"))
    await settle()
    expect(updates.count).toBe(before)
  })

  test("a 401 after unmount does not end the session", async () => {
    const reqs = pendingFetch()
    const hit = vi.fn()
    const off = onUnauthorized(hit)
    const { unmount } = renderHook(() => useResource("/api/a"))
    unmount()
    reqs[0]!.resolve(fail(401))
    await settle()
    expect(hit).not.toHaveBeenCalled()
    off()
  })

  test("when the path goes to null, the old reply is dropped", async () => {
    const reqs = pendingFetch()
    const { result, rerender } = renderHook(({ path }: { path: string | null }) => useResource<{ n: number }>(path), {
      initialProps: { path: "/api/a" as string | null },
    })
    expect(result.current.loading).toBe(true)
    rerender({ path: null })
    expect(reqs[0]!.signal?.aborted).toBe(true)
    expect(result.current.loading).toBe(false)
    const before = updates.count
    await act(async () => {
      reqs[0]!.resolve(json({ n: 1 }))
      await settle()
    })
    expect(updates.count).toBe(before)
    expect(result.current.data).toBeUndefined()
    expect(reqs).toHaveLength(1)
  })

  test("after a path change, only the new path's reply shows", async () => {
    const reqs = pendingFetch()
    const { result, rerender } = renderHook(({ path }: { path: string }) => useResource<{ n: number }>(path), {
      initialProps: { path: "/api/a" },
    })
    rerender({ path: "/api/b" })
    expect(reqs.map((r) => r.url)).toEqual(["/api/a", "/api/b"])
    expect(reqs[0]!.signal?.aborted).toBe(true)
    expect(reqs[1]!.signal?.aborted).toBe(false)
    await act(async () => {
      reqs[1]!.resolve(json({ n: 2 }))
      await settle()
    })
    await act(async () => {
      reqs[0]!.resolve(json({ n: 1 }))
      await settle()
    })
    expect(result.current.data).toEqual({ n: 2 })
  })
})

describe("CopyButton", () => {
  // Only the reset timer is faked: the button and the clipboard settle on real promises.
  // Testing Library's async wrapper drains on a setTimeout it only advances under Jest's fake
  // timers, so user-event waits on a plain pass-through here instead.
  let asyncWrapper: ReturnType<typeof getConfig>["asyncWrapper"]
  beforeEach(() => {
    asyncWrapper = getConfig().asyncWrapper
    configure({ asyncWrapper: (cb) => cb() })
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
  })
  afterEach(() => {
    vi.restoreAllMocks()
    vi.useRealTimers()
    configure({ asyncWrapper })
    delete (navigator as { clipboard?: Clipboard }).clipboard
  })

  const button = () => screen.getByRole("button", { name: "Copy key" })
  /** A user, with a plain clipboard in place of user-event's own (which waits on timers). */
  const setup = () => {
    const user = userEvent.setup({ delay: null })
    Object.defineProperty(navigator, "clipboard", { value: { writeText: vi.fn(async () => {}) }, configurable: true })
    return user
  }
  // The click goes inside `act`, so the render that follows the clipboard write is flushed before `act` returns.
  // Outside it, that render waits on React's scheduler, which puts it off when the machine is slow.
  const copy = async (user: ReturnType<typeof userEvent.setup>) => {
    await act(async () => {
      await user.click(button())
    })
  }

  /** The copy reset (1600ms) timers, as set and cleared; ui-sdk's own timers are left out. */
  const trackResets = () => {
    const set = vi.spyOn(globalThis, "setTimeout")
    const clear = vi.spyOn(globalThis, "clearTimeout")
    return {
      set: () => set.mock.calls.flatMap((c, i) => (c[1] === 1600 ? [set.mock.results[i]!.value as unknown] : [])),
      cleared: () => clear.mock.calls.map((c) => c[0] as unknown),
    }
  }

  test("unmounting clears the pending reset", async () => {
    const user = setup()
    const { unmount } = render(<CopyButton text="secret" what="key" />)
    const resets = trackResets()
    await copy(user)
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith("secret")
    expect(button()).toHaveTextContent("Copied")
    const [reset] = resets.set()
    expect(resets.set()).toHaveLength(1)
    expect(resets.cleared()).not.toContain(reset)
    unmount()
    expect(resets.cleared()).toContain(reset)
    const before = updates.count
    vi.advanceTimersByTime(2000)
    expect(updates.count).toBe(before)
  })

  test("a second click restarts the reset instead of stacking a second one", async () => {
    const user = setup()
    render(<CopyButton text="secret" what="key" />)
    const resets = trackResets()
    await copy(user)
    act(() => vi.advanceTimersByTime(1000))
    await copy(user)
    const [first, second] = resets.set()
    expect(resets.set()).toHaveLength(2)
    expect(resets.cleared()).toContain(first)
    act(() => vi.advanceTimersByTime(1000))
    // The first click's reset would have fired at 1600ms.
    expect(button()).toHaveTextContent("Copied")
    act(() => vi.advanceTimersByTime(600))
    expect(button()).not.toHaveTextContent("Copied")
    expect(button()).toHaveTextContent("Copy")
    expect(resets.cleared()).not.toContain(second)
  })
})

describe("App", () => {
  const status = (reqs: Pending[]) => reqs.find((r) => r.url === "/api/auth/status")!

  test("unmounting during the status check drops its reply", async () => {
    const reqs = pendingFetch()
    const view = render(<App />)
    const req = status(reqs)
    view.unmount()
    expect(req.signal?.aborted).toBe(true)
    const before = updates.count
    req.resolve(json({ portal_auth: "none", authenticated: true }))
    await settle()
    expect(updates.count).toBe(before)
  })

  test("unmounting during the status check drops its failure", async () => {
    const reqs = pendingFetch()
    const hit = vi.fn()
    const off = onUnauthorized(hit)
    const view = render(<App />)
    view.unmount()
    const before = updates.count
    status(reqs).resolve(fail(401))
    await settle()
    expect(updates.count).toBe(before)
    expect(hit).not.toHaveBeenCalled()
    off()
  })

  test("unmounting during the status check drops a network failure", async () => {
    const reqs = pendingFetch()
    const view = render(<App />)
    view.unmount()
    const before = updates.count
    status(reqs).reject(new TypeError("Failed to fetch"))
    await settle()
    expect(updates.count).toBe(before)
  })
})
