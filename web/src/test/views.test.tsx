import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { demoFetch } from "../api/demo"
import type { Account, Provider, Recommendation } from "../api/types"
import { Accounts, criticalBadge } from "../views/Accounts"
import { Resets, plannedAt } from "../views/Resets"
import { openGroups, openWallGroups, reply, showList, stubFetchWithDemo, type Call } from "./fetch-demo"

let calls: Call[]
beforeEach(() => {
  calls = stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => vi.unstubAllGlobals())

/** Opens an account's detail drawer from its row and returns the drawer. */
async function openDrawer(name: string) {
  const user = userEvent.setup()
  // Rows in a collapsed Wall group are not on screen until it opens.
  await openWallGroups()
  // An Antigravity account sits in both lanes: either row opens the same drawer.
  await user.click((await screen.findAllByRole("button", { name: `${name} details` }))[0]!)
  return await screen.findByRole("dialog", { name })
}

describe("Accounts", () => {
  test("HTTP OAuth is offered for Claude Code and Codex, never for Antigravity", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    let drawer = await openDrawer("Claude Max #1")
    expect(within(drawer).getByRole("switch", { name: "HTTP OAuth for Claude Max #1" })).toBeInTheDocument()
    await user.click(within(drawer).getByRole("button", { name: "Close" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    drawer = await openDrawer("OpenAI Pro #1")
    expect(within(drawer).getByRole("switch", { name: "HTTP OAuth for OpenAI Pro #1" })).toBeInTheDocument()
    await user.click(within(drawer).getByRole("button", { name: "Close" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
    drawer = await openDrawer("Antigravity Ultra #1")
    expect(within(drawer).queryByRole("switch", { name: /HTTP OAuth/ })).toBeNull()
    expect(within(drawer).getByText("App connection only")).toBeInTheDocument()
  })

  test("toggling HTTP OAuth sends a PATCH with CSRF", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    const drawer = await openDrawer("Claude Max #1")
    await user.click(within(drawer).getByRole("switch", { name: "HTTP OAuth for Claude Max #1" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH" && c.url === "/api/accounts/cc-max-1")).toBe(true))
    const call = calls.find((c) => c.method === "PATCH")!
    expect(call.body).toEqual({ http_oauth_enabled: true })
    expect(call.headers["X-Pill-Router-CSRF"]).toBe("1")
  })

  test("a Grok account asks before it connects straight to xAI, and not on the way back", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    const drawer = await openDrawer("Grok #1")
    const patches = () => calls.filter((c) => c.method === "PATCH")
    const control = () => within(drawer).getByRole("switch", { name: "HTTP OAuth for Grok #1", hidden: true })
    expect(control()).toHaveAttribute("data-agent-confirm")

    await user.click(control())
    let ask = await screen.findByRole("alertdialog", { name: "Connect Grok #1 straight to xAI?" })
    // What it gives, that xAI hasn't allowed it, and what it could cost.
    expect(ask).toHaveTextContent("Coding apps can then use their tools with this plan. xAI hasn't said this is allowed, and could limit or suspend the account.")
    expect(within(ask).getByRole("button", { name: "Connect" })).toHaveAttribute("data-agent-confirm", "Connects Grok #1 straight to xAI")
    await user.click(within(ask).getByRole("button", { name: "Cancel" }))
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    expect(patches()).toHaveLength(0)
    expect(control()).not.toBeChecked()

    await user.click(control())
    ask = await screen.findByRole("alertdialog", { name: "Connect Grok #1 straight to xAI?" })
    await user.click(within(ask).getByRole("button", { name: "Connect" }))
    await waitFor(() => expect(control()).toBeChecked())
    expect(patches().map((c) => c.body)).toEqual([{ http_oauth_enabled: true }])
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())

    await user.click(control())
    await waitFor(() => expect(control()).not.toBeChecked())
    expect(screen.queryByRole("alertdialog")).toBeNull()
    expect(patches().map((c) => c.body)).toEqual([{ http_oauth_enabled: true }, { http_oauth_enabled: false }])
  })

  test("every provider opens as a collapsed Wall; List shows its flat rows", async () => {
    render(<Accounts />)
    const claude = await screen.findByRole("region", { name: "Claude Code" })
    for (const name of ["Claude Code", "Codex", "Antigravity (Gemini)", "Antigravity (Third-party models)", "Muse", "Grok"]) {
      const block = screen.getByRole("region", { name })
      expect(within(within(block).getByRole("radiogroup", { name: `${name} layout` })).getByRole("radio", { name: "Wall" })).toBeChecked()
      expect(block.querySelector(".wall")).not.toBeNull()
      expect(block.querySelectorAll(".arow2")).toHaveLength(0)
    }
    expect(within(claude).queryByText("Claude Max #1")).toBeNull()
    await showList("Claude Code")
    expect(within(claude).getByText("Claude Max #1")).toBeInTheDocument()
    expect(within(claude).queryAllByRole("button", { expanded: false })).toHaveLength(0)
    // Row actions sit outside the name button.
    const open = within(claude).getByRole("button", { name: "Claude Max #1 details" })
    expect(within(open).queryByRole("switch")).toBeNull()
    // The other providers keep their own Wall.
    expect(screen.getByRole("region", { name: "Codex" }).querySelectorAll(".arow2")).toHaveLength(0)
  })

  test("an account opens to its quota, 24h usage and banked resets", async () => {
    render(<Accounts />)
    const drawer = await openDrawer("Claude Max #1")
    expect(within(drawer).getByText("5 hour")).toBeInTheDocument()
    expect(within(drawer).getByText("Fable weekly")).toBeInTheDocument()
    expect(within(drawer).getByText("66% left")).toBeInTheDocument()
    await waitFor(() => expect(within(drawer).getByText(/requests · .* tokens/)).toBeInTheDocument())
    expect(within(drawer).getByRole("button", { name: "Use reset: Weekly reset on Claude Max #1" })).toBeInTheDocument()
    expect(within(drawer).getByText("Measured from use")).toBeInTheDocument()
  })

  test("Antigravity accounts show their family quota", async () => {
    render(<Accounts />)
    const drawer = await openDrawer("Antigravity Ultra #1")
    const labels = ["Third-party models 5h", "Third-party models weekly", "Gemini 5h", "Gemini weekly"]
    const rows = labels.map((l) => within(drawer).getByText(l))
    // Each family's 5h window sits right above its weekly one.
    rows.slice(1).forEach((row, i) => expect(rows[i]!.compareDocumentPosition(row) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy())
    expect(within(drawer).getByText("40% left")).toBeInTheDocument()
    expect(within(drawer).getByText("65% left")).toBeInTheDocument()
    expect(within(drawer).getByText("52% left")).toBeInTheDocument()
    expect(within(drawer).getByText("Estimated from plan")).toBeInTheDocument()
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
    await openGroups()
    const rows = await screen.findAllByRole("button", { name: /^Use reset/ })
    const trigger = rows.find((b) => !(b as HTMLButtonElement).disabled)!
    trigger.focus()
    await user.keyboard("{Enter}")
    const dlg = await screen.findByRole("alertdialog")
    expect(within(dlg).getByRole("heading")).toHaveTextContent(/^Use/)
    await user.keyboard("{Escape}")
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    expect(document.activeElement).toBe(trigger)
    expect(calls.some((c) => c.url.includes("/spend"))).toBe(false)
  })

  test("banked resets start collapsed by provider", async () => {
    const user = userEvent.setup()
    render(<Resets />)
    const claude = await screen.findByRole("button", { name: /^Claude Code/ })
    expect(claude).toHaveAttribute("aria-expanded", "false")
    expect(claude).toHaveTextContent("2 resets · 1 scheduled")
    expect(screen.getByRole("button", { name: /^Codex/ })).toHaveTextContent("1 reset · 1 scheduled")
    expect(screen.queryByText("Weekly reset · Claude Max #1")).toBeNull()
    expect(screen.queryByRole("radiogroup", { name: "Policy for Weekly reset on Claude Max #1" })).toBeNull()
    // Provider policies stay in reach without opening anything.
    expect(screen.getByRole("radiogroup", { name: "Policy for Claude Code" })).toBeInTheDocument()
    await user.click(claude)
    expect(await screen.findByText("Weekly reset · Claude Max #1")).toBeInTheDocument()
    expect(screen.getByText("Fable reset · Claude Max #5")).toBeInTheDocument()
    expect(screen.getByRole("radiogroup", { name: "Policy for Weekly reset on Claude Max #1" })).toBeInTheDocument()
    expect(screen.getByRole("button", { name: "Use reset: Weekly reset on Claude Max #1" })).toBeInTheDocument()
    expect(screen.queryByText("Week restart · OpenAI Pro #1")).toBeNull()
  })

  test("a scoped reset that restores its weekly share says so", async () => {
    const user = userEvent.setup()
    const list = structuredClone((await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts)
    const owner = list.find((a) => a.grants.some((g) => g.id === "g-cc5-fable"))!
    const fable = owner.grants.find((g) => g.id === "g-cc5-fable")!
    fable.effective_mode = "auto"
    const kept = { ...fable, id: "g-cc5-fable-kept", label: "Fable-only reset", gives_back_weekly: false }
    owner.grants.push(kept)
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: list } })
    render(<Resets />)
    await user.click(await screen.findByRole("button", { name: /^Claude Code/ }))
    expect(await screen.findByText("Fable + weekly share")).toBeInTheDocument()
    expect(screen.getByText("Fable only")).toBeInTheDocument()
    await user.click(screen.getByRole("button", { name: "Use reset: Fable reset on Claude Max #5" }))
    const dlg = await screen.findByRole("alertdialog")
    expect(dlg).toHaveTextContent(
      "Clears Fable usage and restores its share of your 5-hour and weekly limits. The account keeps its reset date."
    )
    expect(calls.some((c) => c.url.includes("/spend"))).toBe(false)
  })

  test("banked resets of a provider the portal does not know yet come after the known ones", async () => {
    const user = userEvent.setup()
    const list = structuredClone((await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts)
    const donor = list.find((a) => a.grants.length > 0)!
    const extra: Account = {
      ...donor,
      id: "zeta-1",
      label: "Zeta #1",
      provider: "zeta" as Provider,
      grants: [{ ...donor.grants[0]!, id: "zeta-grant-1" }],
    }
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: [...list, extra] } })
    render(<Resets />)
    const zeta = await screen.findByRole("button", { name: /^zeta/ })
    const groups = screen.getAllByRole("heading", { level: 3 })
    expect(groups[groups.length - 1]).toContainElement(zeta)
    expect(screen.getByRole("button", { name: /^Claude Code/ })).toBeInTheDocument()
    expect(screen.getByRole("radiogroup", { name: "Policy for zeta" })).toBeInTheDocument()
    await user.click(zeta)
    expect(await screen.findByText(/· Zeta #1$/)).toBeInTheDocument()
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
    for (const label of ["Overview", "Forecast", "Routes", "Accounts", "Usage", "Access"]) {
      expect(within(nav).getByRole("link", { name: new RegExp(`^${label}`) })).toBeInTheDocument()
    }
    expect(await screen.findByRole("heading", { level: 2, name: /^0% Codex usable until/ })).toBeInTheDocument()
    await act(async () => {})
  })

  test("the phone tab bar holds the four main screens and More holds the rest", async () => {
    const user = userEvent.setup()
    window.history.replaceState(null, "", "/usage")
    render(<App />)
    const bar = await screen.findByRole("navigation", { name: "Primary" })
    expect(within(bar).getAllByRole("link").map((a) => a.textContent)).toEqual(["Overview", "Forecast", expect.stringMatching(/^Accounts/), "Routes"])
    const more = within(bar).getByRole("button", { name: "More" })
    expect(more).toHaveAttribute("data-active")
    await user.click(more)
    const sheet = await screen.findByRole("dialog", { name: "More" })
    expect(within(sheet).getByRole("link", { name: "Usage" })).toHaveAttribute("aria-current", "page")
    expect(within(sheet).getByRole("radiogroup", { name: "Theme" })).toBeInTheDocument()
    await user.click(within(sheet).getByRole("link", { name: "Access" }))
    expect(window.location.pathname).toBe("/access")
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "More" })).toBeNull())
    await act(async () => {})
  })
})

describe("Rename account", () => {
  async function openRename(name: string) {
    const user = userEvent.setup()
    const drawer = await openDrawer(name)
    await user.click(within(drawer).getByRole("button", { name: `Rename ${name}` }))
    return await screen.findByRole("dialog", { name: `Rename ${name}` })
  }

  test("a blank label cannot be saved", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    const dialog = await openRename("Claude Max #1")
    const input = within(dialog).getByLabelText("Label")
    await user.clear(input)
    await user.type(input, "   ")
    expect(within(dialog).getByRole("button", { name: "Save" })).toBeDisabled()
    await user.keyboard("{Enter}")
    expect(screen.getByRole("dialog", { name: "Rename Claude Max #1" })).toBeInTheDocument()
    expect(calls.some((c) => c.method === "PATCH")).toBe(false)
  })

  test("a rejected label keeps the dialog open with the error", async () => {
    const user = userEvent.setup()
    calls = stubFetchWithDemo({
      "PATCH /api/accounts/cc-max-1": reply(400, { error: { type: "invalid_request", message: "`label` cannot contain control characters" } }),
    })
    render(<Accounts />)
    const dialog = await openRename("Claude Max #1")
    const input = within(dialog).getByLabelText("Label")
    await user.clear(input)
    await user.type(input, "Other{Enter}")
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("control characters")
    expect(screen.getAllByText("Claude Max #1").length).toBeGreaterThan(0)
  })

  test("the overview's rename link opens the dialog for that account", async () => {
    window.history.replaceState(null, "", "/accounts?rename=cc-max-3")
    render(<Accounts />)
    const dialog = await screen.findByRole("dialog", { name: "Rename Claude Max #3" })
    expect((within(dialog).getByLabelText("Label") as HTMLInputElement).value).toBe("Claude Max #3")
    window.history.replaceState(null, "", "/")
  })

  // Demo state persists within this file, so the rename runs last on its own account.
  test("sends the trimmed label and shows it in the list", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    const dialog = await openRename("Claude Max #2")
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

describe("Accounts edge cases", () => {
  async function demoAccounts(): Promise<Account[]> {
    return structuredClone((await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts)
  }

  test("a failed usage request says usage is unavailable, not that there were none", async () => {
    calls = stubFetchWithDemo({ "GET /api/usage": reply(500, { error: { type: "internal", message: "boom" } }) })
    render(<Accounts />)
    const drawer = await openDrawer("Claude Max #1")
    expect(await within(drawer).findByText("Usage unavailable")).toBeInTheDocument()
    expect(within(drawer).queryByText("No requests")).toBeNull()
  })

  test("accounts without a label are named by id in every control", async () => {
    const list = await demoAccounts()
    const target = list.find((a) => a.id === "cc-max-1")!
    target.label = ""
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: list } })
    render(<Accounts />)
    const drawer = await openDrawer("cc-max-1")
    for (const name of ["Check cc-max-1", "Rename cc-max-1", "Remove cc-max-1"]) {
      expect(within(drawer).getByRole("button", { name })).toBeInTheDocument()
    }
    expect(within(drawer).getByRole("switch", { name: "Enable cc-max-1" })).toBeInTheDocument()
    expect(within(drawer).getByRole("switch", { name: "HTTP OAuth for cc-max-1" })).toBeInTheDocument()
    expect(screen.queryByRole("button", { name: "Check " })).toBeNull()
  })

  test("a provider flags accounts that need a sign-in or verification", async () => {
    const list = await demoAccounts()
    for (const a of list) {
      a.needs_signin = false
      a.validation_required = false
    }
    const codex = list.filter((a) => a.provider === "codex")
    codex[0]!.needs_signin = true
    const ag = list.find((a) => a.provider === "antigravity")!
    ag.validation_required = true
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: list } })
    render(<Accounts />)
    const codexGroup = await screen.findByRole("region", { name: "Codex" })
    await openWallGroups()
    expect(within(codexGroup).getByText("1 needs sign-in")).toHaveClass("tag-crit")
    expect(within(codexGroup).getByRole("button", { name: "Sign in OpenAI Pro #1" })).toBeInTheDocument()
    const agGroup = screen.getByRole("region", { name: "Antigravity (Gemini)" })
    expect(within(agGroup).getByText("1 to verify")).toHaveClass("tag-crit")
    const muse = screen.getByRole("region", { name: "Muse" })
    expect(within(muse).queryByText(/sign-in|verify|need action/)).toBeNull()
  })

  test("accounts of a provider the portal does not know yet are still listed", async () => {
    const list = await demoAccounts()
    const extra = { ...list[0], id: "zeta-1", label: "Zeta #1", provider: "zeta" as Provider, grants: [], buckets: [] }
    calls = stubFetchWithDemo({ "GET /api/accounts": { accounts: [...list, extra] } })
    render(<Accounts />)
    await openWallGroups()
    await screen.findByText("Zeta #1")
    const groups = screen.getAllByRole("heading", { level: 3 })
    expect(groups[groups.length - 1]).toHaveTextContent(/^zeta/)
  })

  test("criticalBadge ignores disabled accounts and summarises mixes", () => {
    const base = { enabled: true, needs_signin: false, validation_required: false } as Account
    expect(criticalBadge([base])).toBeNull()
    expect(criticalBadge([{ ...base, needs_signin: true }, { ...base, needs_signin: true }])).toBe("2 need sign-in")
    expect(criticalBadge([{ ...base, needs_signin: true }, { ...base, validation_required: true }])).toBe("2 need action")
    expect(criticalBadge([{ ...base, needs_signin: true, enabled: false }])).toBeNull()
  })
})

describe("Reset plan agreement", () => {
  const rec = (over: Partial<Recommendation>): Recommendation =>
    ({
      grant_id: "g",
      account_id: "a",
      provider: "claude_code",
      label: "Reset",
      action: { type: "schedule_at", at: "2030-01-01T00:00:00Z" },
      effective_mode: "auto",
      scheduled_at: "2030-01-01T00:00:00Z",
      expires_at: null,
      hours_gained: 0,
      api_usd_saved: 0,
      forfeited_refill_usd: 0,
      net_value_usd: 0,
      trigger: "none",
      reason: "",
      ...over,
    }) as Recommendation

  test("the plan's own mode wins over the grant's", () => {
    expect(plannedAt(rec({}), "hold")).toBe("2030-01-01T00:00:00Z")
    expect(plannedAt(rec({ effective_mode: "hold" }), "auto")).toBeNull()
    expect(plannedAt(rec({ action: { type: "hold" } as Recommendation["action"] }))).toBeNull()
    expect(plannedAt(rec({ scheduled_at: null, action: { type: "spend_now" } as Recommendation["action"] }))).toBeNull()
    expect(plannedAt(undefined, "auto")).toBeNull()
  })
})
