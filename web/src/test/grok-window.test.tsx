import { cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, AccountCapacity, QuotaBucket, RouteTestReport } from "../api/types"
import { AccountList, AccountRow, ProviderHead } from "../components/Capacity"
import { eventWord, laneWord } from "../components/ForecastChart"
import { deriveAccountCapacity, deriveProviderCapacity, planWindow, windowWord } from "../lib/capacity"
import { capSkip, skipReason } from "../lib/format"
import { Accounts } from "../views/Accounts"
import { Routes } from "../views/Routes"
import { stubFetchWithDemo } from "./fetch-demo"

beforeEach(() => window.history.replaceState(null, "", "/"))
afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

const NOW = Date.parse("2027-01-10T10:00:00Z")
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h = 400): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null })

function acct(id: string, buckets: QuotaBucket[], over: Partial<Account> = {}): Account {
  return {
    id,
    provider: "grok",
    label: id,
    plan_tier: "SuperGrok",
    enabled: true,
    http_oauth_enabled: false,
    http_oauth_supported: false,
    status: "active",
    needs_signin: false,
    validation_required: false,
    expiring_soon: false,
    last_error: null,
    last_checked_at: inH(-0.05),
    credential_expires_at: null,
    buckets,
    lock: null,
    active_sessions: 0,
    grants: [],
    ...over,
  }
}

/** A monthly account and its capacity as the router sends it: a spent month is `group_spent`, bound by `spend_cap`. */
function monthly(id: string, used: number, over: Partial<AccountCapacity> = {}): { a: Account; c: AccountCapacity } {
  const a = acct(id, [bucket("spend_cap", used)])
  const spent = used >= 100
  const c = { ...deriveAccountCapacity(a, NOW), state: spent ? ("group_spent" as const) : ("ready" as const), binding: "spend_cap", ...over }
  return { a, c }
}
const weekly = (id: string, used: number) => {
  const a = acct(id, [bucket("seven_day", used, 74)])
  return { a, c: deriveAccountCapacity(a, NOW) }
}

const row = (x: { a: Account; c: AccountCapacity }) => {
  render(<AccountRow cap={x.c} account={x.a} now={NOW} onOpen={() => {}} />)
  return document.querySelector<HTMLElement>(".arow2")!
}

describe("a Grok plan metered by the month", () => {
  test("only a Grok account with quota and no week is a monthly one", () => {
    expect(planWindow(monthly("m", 37).c)).toBe("month")
    expect(planWindow(weekly("w", 37).c)).toBe("week")
    expect(planWindow(deriveAccountCapacity(acct("new", []), NOW))).toBe("week")
    expect(planWindow({ ...monthly("x", 37).c, provider: "codex" })).toBe("week")
  })

  test("its row names the month", () => {
    const r = row(monthly("m", 37))
    expect(r).toHaveTextContent("Month63%")
    expect(r).not.toHaveTextContent("Week")
    expect(within(r).getByRole("img", { name: "m month: 63% usable" })).toBeInTheDocument()
  })

  test("a spent one reads Month spent, never Group or Week spent", () => {
    const r = row(monthly("m", 100))
    expect(r).toHaveTextContent("Month spent")
    expect(r).not.toHaveTextContent(/Group spent|Week spent/)
  })

  test("a resting one keeps its room, out of reach, as a weekly one does", () => {
    const x = monthly("m", 25, { binding: "rest", routing_priority: "rest", usable_now_pct: 0, trapped_week_pct: 0 })
    const r = row(x)
    expect(r).toHaveTextContent("Month75%")
    expect(r).toHaveTextContent("Resting")
    expect(within(r).getByRole("img", { name: "m month: 0% usable, 75% trapped" })).toBeInTheDocument()
  })

  test("the provider header and the spent group name the month, or the quota when weeks and months mix", () => {
    const month = [monthly("a", 37).c, monthly("b", 100).c]
    const mixed = [...month, weekly("c", 100).c]
    const head = (caps: AccountCapacity[]) => {
      cleanup()
      render(
        <>
          <ProviderHead cap={deriveProviderCapacity("grok", caps)} accounts={caps} />
          <AccountList provider="grok" caps={caps} now={NOW} onOpen={() => {}} actionFor={() => null} />
        </>
      )
      return [document.querySelectorAll(".phead dt")[1]!.textContent, document.querySelector(".pool-k")!.textContent, screen.getByRole("button", { name: /spent/ }).querySelector(".nm")!.textContent]
    }
    expect(head(month)).toEqual(["Month left", "Month", "Month spent"])
    expect(head(mixed)).toEqual(["Quota left", "Quota", "Quota spent"])
    expect(head([weekly("c", 100).c])).toEqual(["Week left", "Week", "Week spent"])
    // A switched-off account takes no part in the pool, so it doesn't name it.
    expect(windowWord([...month, { ...weekly("off", 10).c, enabled: false }])).toBe("Month")
  })

  test("a skip names the month; a Codex workspace's cap stays a spend cap", () => {
    expect(skipReason("EXHAUSTED:spend_cap", "grok")).toBe("Out of quota (Monthly)")
    expect(skipReason("EXHAUSTED:seven_day", "grok")).toBe("Out of quota (Weekly)")
    expect(skipReason("EXHAUSTED:spend_cap", "codex")).toBe("Out of quota (Spend cap)")
    expect(capSkip(undefined, "EXHAUSTED:spend_cap", "grok")).toEqual({ text: "Out of quota (Monthly)", paused: false })
  })

  test("Test route reads a skipped account's window by its provider", async () => {
    const user = userEvent.setup()
    const report: RouteTestReport = {
      model: "grok-4.6",
      session: "s",
      ok: false,
      error: null,
      source: null,
      affinity: { decision: "failover", from: "acct:grok-1", reason: "EXHAUSTED:spend_cap" },
      chain: [],
      selected: null,
      plan: null,
      api_tiers: [],
      skipped: [
        ["acct:grok-1", "EXHAUSTED:spend_cap"],
        ["acct:codex-pro-1", "EXHAUSTED:spend_cap"],
      ],
    }
    stubFetchWithDemo({ "POST /api/route/test": report })
    render(<Routes />)
    const box = (await screen.findByRole("heading", { name: "Test route" })).closest("section")!
    await user.type(within(box).getByRole("textbox", { name: "Model" }), "x")
    await user.click(within(box).getByRole("button", { name: "Test route" }))
    await waitFor(() => expect(box).toHaveTextContent("Grok #1 · Out of quota (Monthly)"))
    expect(box).toHaveTextContent("Moved off Grok #1: Out of quota (Monthly)")
    expect(box).toHaveTextContent("OpenAI Pro #1 · Out of quota (Spend cap)")
  })
})

describe("Grok's device sign-in", () => {
  test("shows the page and the code, never the router's line for API callers", async () => {
    const user = userEvent.setup()
    const url = "https://accounts.x.ai/oauth2/device?user_code=WDJB-MJHT"
    const calls = stubFetchWithDemo({
      "POST /api/accounts/signin/start": {
        flow_id: "flow-1",
        provider: "grok",
        kind: "device_code",
        auth_url: url,
        user_code: "WDJB-MJHT",
        expires_at: "2027-01-01T00:15:00Z",
        instructions: "Open the link, enter the code, approve, then call complete with this flow id.",
      },
    })
    render(<Accounts />)
    await user.click(await screen.findByRole("button", { name: "Add account" }))
    const dlg = await screen.findByRole("dialog")
    await user.click(within(dlg).getByRole("radio", { name: "Grok" }))
    await user.click(within(dlg).getByRole("button", { name: "Continue" }))
    expect(await within(dlg).findByText("WDJB-MJHT")).toBeInTheDocument()
    expect(calls.find((c) => c.url === "/api/accounts/signin/start")?.body).toMatchObject({ provider: "grok" })
    expect(within(dlg).getByRole("link", { name: "Open" })).toHaveAttribute("href", url)
    expect(within(dlg).getByText("Open this page")).toBeInTheDocument()
    expect(dlg).not.toHaveTextContent(/flow id|call complete/)
  })

  test("the demo offers Grok as a device sign-in", async () => {
    expect(await demoFetch("POST", "/api/accounts/signin/start", { provider: "grok", label: "x" })).toMatchObject({ kind: "device_code", user_code: "WDJB-MJHT" })
  })
})

describe("forecast words", () => {
  test("a monthly plan's refill is the month's, and any other plan's the week's", () => {
    expect(eventWord({ kind: "reset_7d", monthly: true })).toBe("Month refills")
    expect(eventWord({ kind: "exhaust_7d", monthly: true })).toBe("Month runs out")
    expect(eventWord({ kind: "reset_7d" })).toBe("Week refills")
    expect(eventWord({ kind: "reset_5h" })).toBe("5h window refills")
  })

  test("a spent lane is named after the plans it stands for", () => {
    expect(laneWord("week_spent", [{ monthly: true }])).toBe("Month spent")
    expect(laneWord("week_spent", [{}])).toBe("Week spent")
    expect(laneWord("week_spent", [{ monthly: true }, {}])).toBe("Quota spent")
    expect(laneWord("ready", [{ monthly: true }])).toBe("Ready")
  })
})
