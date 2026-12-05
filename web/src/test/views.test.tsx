import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { Accounts } from "../views/Accounts"
import { Resets } from "../views/Resets"
import { reply, stubFetchWithDemo, type Call } from "./fetch-demo"

let calls: Call[]
beforeEach(() => {
  calls = stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => vi.unstubAllGlobals())

describe("Accounts", () => {
  test("HTTP OAuth is offered only for Claude Code and Codex", async () => {
    render(<Accounts />)
    await screen.findByText("Claude Max #1")
    expect(screen.getByRole("switch", { name: "HTTP OAuth for Claude Max #1" })).toBeInTheDocument()
    expect(screen.getByRole("switch", { name: "HTTP OAuth for OpenAI Pro #1" })).toBeInTheDocument()
    expect(screen.queryByRole("switch", { name: /HTTP OAuth for Antigravity/ })).toBeNull()
    expect(screen.queryByRole("switch", { name: /HTTP OAuth for Muse/ })).toBeNull()
    expect(screen.getAllByText("ACP only").length).toBeGreaterThanOrEqual(3)
  })

  test("toggling HTTP OAuth sends a PATCH with CSRF", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    const sw = await screen.findByRole("switch", { name: "HTTP OAuth for Claude Max #1" })
    await user.click(sw)
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH" && c.url === "/api/accounts/cc-max-1")).toBe(true))
    const call = calls.find((c) => c.method === "PATCH")!
    expect(call.body).toEqual({ http_oauth_enabled: true })
    expect(call.headers["X-Pill-Router-CSRF"]).toBe("1")
  })

  test("API keys are write-only: the form never echoes a saved key", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Anthropic API")
    await user.click(screen.getByRole("button", { name: "Edit Anthropic API" }))
    const dialog = await screen.findByRole("dialog")
    const key = within(dialog).getByLabelText("Add a key") as HTMLInputElement
    expect(key.value).toBe("")
    expect(key.type).toBe("password")
  })
})

describe("Resets", () => {
  test("Spend now asks first, then Escape closes and returns focus", async () => {
    const user = userEvent.setup()
    render(<Resets />)
    const rows = await screen.findAllByRole("button", { name: /^Spend now/ })
    const trigger = rows.find((b) => !(b as HTMLButtonElement).disabled)!
    trigger.focus()
    await user.keyboard("{Enter}")
    const dlg = await screen.findByRole("alertdialog")
    expect(within(dlg).getByRole("heading")).toHaveTextContent(/^Spend/)
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    expect(document.activeElement).toBe(trigger)
    expect(calls.some((c) => c.url.includes("/spend"))).toBe(false)
  })

  test("auto-consume is on by default and the switch posts the policy", async () => {
    const user = userEvent.setup()
    render(<Resets />)
    const sw = await screen.findByRole("switch", { name: "Auto-consume" })
    await waitFor(() => expect(sw).toBeEnabled())
    expect(sw).toBeChecked()
    await user.click(sw)
    await waitFor(() =>
      expect(
        calls.some((c) => c.url === "/api/resets/policy" && (c.body as { auto_consume_enabled?: boolean }).auto_consume_enabled === false)
      ).toBe(true)
    )
  })
})

describe("App", () => {
  test("password mode shows the sign-in gate with the pill router mark", async () => {
    vi.unstubAllGlobals()
    stubFetchWithDemo({ "GET /api/auth/status": { portal_auth: "password", authenticated: false } })
    render(<App />)
    expect(await screen.findByRole("heading", { name: "Sign in" })).toBeInTheDocument()
    expect(screen.getByRole("img", { name: "pill router" })).toBeInTheDocument()
    expect(screen.queryByRole("img", { name: "pill.dev" })).toBeNull()
  })

  test("the shell renders navigation and the overview answer", async () => {
    render(<App />)
    const nav = await screen.findByRole("navigation", { name: "Main" })
    for (const label of ["Overview", "Resets", "Routes", "Accounts", "Usage", "Access"]) {
      expect(within(nav).getByRole("link", { name: new RegExp(`^${label}`) })).toBeInTheDocument()
    }
    expect(await screen.findByText("3.8 days")).toBeInTheDocument()
    await act(async () => {})
  })
})

describe("Rename account", () => {
  test("a blank label cannot be saved", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Claude Max #1")
    await user.click(screen.getByRole("button", { name: "Rename Claude Max #1" }))
    const dialog = await screen.findByRole("dialog")
    const input = within(dialog).getByLabelText("Label")
    await user.clear(input)
    await user.type(input, "   ")
    expect(within(dialog).getByRole("button", { name: "Save" })).toBeDisabled()
    await user.keyboard("{Enter}")
    expect(screen.getByRole("dialog")).toBeInTheDocument()
    expect(calls.some((c) => c.method === "PATCH")).toBe(false)
  })

  test("a rejected label keeps the dialog open with the error", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo({
      "PATCH /api/accounts/cc-max-1": reply(400, { error: { type: "invalid_request", message: "`label` cannot contain control characters" } }),
    })
    render(<Accounts />)
    await screen.findByText("Claude Max #1")
    await user.click(screen.getByRole("button", { name: "Rename Claude Max #1" }))
    const dialog = await screen.findByRole("dialog")
    const input = within(dialog).getByLabelText("Label")
    await user.clear(input)
    await user.type(input, "Other{Enter}")
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("control characters")
    expect(screen.getByText("Claude Max #1")).toBeInTheDocument()
  })

  // Demo state persists within this file, so the rename runs last on its own account.
  test("sends the trimmed label and shows it in the list", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    await screen.findByText("Claude Max #2")
    await user.click(screen.getByRole("button", { name: "Rename Claude Max #2" }))
    const dialog = await screen.findByRole("dialog")
    const input = within(dialog).getByLabelText("Label") as HTMLInputElement
    expect(input.value).toBe("Claude Max #2")
    await user.clear(input)
    await user.type(input, "  Work Claude  {Enter}")
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    const call = calls.find((c) => c.method === "PATCH" && c.url === "/api/accounts/cc-max-2")!
    expect(call.body).toEqual({ label: "Work Claude" })
    expect(call.headers["X-Pill-Router-CSRF"]).toBe("1")
    expect(await screen.findByText("Work Claude")).toBeInTheDocument()
    expect(screen.queryByText("Claude Max #2")).toBeNull()
  })
})
