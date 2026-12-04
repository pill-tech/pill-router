import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { demoFetch } from "../api/demo"
import { Icon } from "../components/Icon"
import { PASSWORD_CHANGED } from "../views/Access"
import { stubFetchWithDemo, type Call } from "./fetch-demo"

type Ctx = { registerTool: ReturnType<typeof vi.fn>; unregisterTool?: ReturnType<typeof vi.fn> }
let calls: Call[]

beforeEach(() => {
  window.history.replaceState(null, "", "/")
})
afterEach(() => {
  vi.unstubAllGlobals()
  delete (document as { modelContext?: Ctx }).modelContext
  delete (navigator as { modelContext?: Ctx }).modelContext
})

describe("WebMCP", () => {
  test("the app registers its agent tools on document.modelContext and removes them on unmount", async () => {
    calls = stubFetchWithDemo()
    const signals: AbortSignal[] = []
    const ctx: Ctx = { registerTool: vi.fn(async (_tool: unknown, opts?: { signal?: AbortSignal }) => void (opts?.signal && signals.push(opts.signal))) }
    ;(document as { modelContext?: Ctx }).modelContext = ctx
    const view = render(<App />)
    await screen.findByRole("navigation", { name: "Main" })
    expect(ctx.registerTool.mock.calls.map((c) => (c[0] as { name: string }).name).sort()).toEqual(["act", "query", "snapshot"])
    view.unmount()
    expect(signals.length).toBeGreaterThan(0)
    expect(signals.every((s) => s.aborted)).toBe(true)
  })

  test("browsers with navigator.modelContext get the same tools, and they run through the bridge", async () => {
    calls = stubFetchWithDemo()
    const ctx: Ctx = { registerTool: vi.fn(), unregisterTool: vi.fn() }
    Object.defineProperty(navigator, "modelContext", { value: ctx, configurable: true })
    const view = render(<App />)
    await screen.findByRole("navigation", { name: "Main" })
    const tools = ctx.registerTool.mock.calls.map((c) => c[0] as { name: string; execute: (i: unknown) => Promise<unknown> })
    expect(tools.map((t) => t.name).sort()).toEqual(["act", "query", "snapshot"])
    const snap = (await tools.find((t) => t.name === "snapshot")!.execute({})) as Array<{ label: string }>
    expect(snap.map((e) => e.label)).toContain("Theme")
    view.unmount()
    expect(ctx.unregisterTool!.mock.calls.map((c) => c[0]).sort()).toEqual(["act", "query", "snapshot"])
  })

  test("without WebMCP nothing is registered and the app still runs", async () => {
    calls = stubFetchWithDemo()
    render(<App />)
    expect(await screen.findByRole("navigation", { name: "Main" })).toBeInTheDocument()
  })
})

describe("Auth boot", () => {
  test("a password-protected portal shows sign-in without loading anything behind it", async () => {
    calls = stubFetchWithDemo({ "GET /api/auth/status": { portal_auth: "password", authenticated: false } })
    render(<App />)
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeInTheDocument()
    expect(screen.queryByRole("navigation", { name: "Main" })).toBeNull()
    expect(calls.map((c) => c.url)).toEqual(["/api/auth/status"])
  })

  test("changing the password ends this session and asks to sign in again", async () => {
    await demoFetch("PUT", "/api/auth/settings", { portal: "password" })
    await demoFetch("POST", "/api/auth/login", { password: "correct horse" })
    calls = stubFetchWithDemo()
    window.history.replaceState(null, "", "/access")
    const user = userEvent.setup()
    render(<App />)
    await user.click(await screen.findByRole("button", { name: "Change password" }))
    const dlg = await screen.findByRole("dialog")
    await user.type(within(dlg).getByLabelText("New password"), "a-longer-secret")
    await user.click(within(dlg).getByRole("button", { name: "Save" }))
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeInTheDocument()
    expect(screen.getByText(PASSWORD_CHANGED)).toBeInTheDocument()
    expect(calls.find((c) => c.method === "PUT")?.body).toEqual({ password: "a-longer-secret" })
    await waitFor(() => expect(screen.queryByRole("navigation", { name: "Main" })).toBeNull())
  })
})

test("icons render as plain SVG children", () => {
  const { container } = render(<Icon name="routes" />)
  const svg = container.querySelector("svg")!
  expect(svg.querySelectorAll("circle")).toHaveLength(3)
  expect(svg.querySelectorAll("path")).toHaveLength(2)
})
