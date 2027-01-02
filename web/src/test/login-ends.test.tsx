import { render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, LoginEnds, LoginsEndingAttention, OverviewResponse } from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { ActivityLog, eventTone } from "../components/ActivityLog"
import { Shell } from "../components/Shell"
import { daySpan, loginEndsSoon, loginEndsText } from "../lib/format"
import { Overview, overviewAlerts } from "../views/Overview"
import { stubFetchWithDemo } from "./fetch-demo"

const DAY = 86_400_000
/** Local noon, so the days read the same in every time zone. */
const NOW = new Date(2027, 0, 2, 12).getTime()
const day = (n: number) => new Date(new Date(2027, 0, 2 + n, 12)).toISOString()
const ends = (from: number, to: number, estimated = true): LoginEnds => ({ earliest: day(from), latest: day(to), estimated })

beforeEach(() => {
  stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

describe("words", () => {
  test("a range names its month once, or both", () => {
    expect(daySpan(day(7), day(10))).toBe("9–12 Jan")
    expect(daySpan(day(-3), day(0))).toBe("30 Dec – 2 Jan")
    expect(daySpan(day(7), day(7))).toBe("9 Jan")
    expect(loginEndsText(ends(7, 10))).toBe("9–12 Jan · estimated")
    expect(loginEndsText(ends(7, 10, false))).toBe("9–12 Jan")
  })

  test("a range of a year or more names both years", () => {
    const on = (y: number, m: number, d: number) => new Date(y, m, d, 12).toISOString()
    expect(daySpan(on(2026, 0, 5), on(2027, 0, 12))).toBe("5 Jan 2026 – 12 Jan 2027")
    expect(daySpan(on(2026, 0, 5), on(2027, 0, 5))).toBe("5 Jan 2026 – 5 Jan 2027")
    expect(daySpan(on(2026, 0, 5), on(2027, 1, 2))).toBe("5 Jan 2026 – 2 Feb 2027")
    expect(daySpan(on(2026, 1, 5), on(2027, 0, 12))).toBe("5 Feb – 12 Jan")
  })

  test("soon starts a week before the soonest end", () => {
    const at = (ms: number): LoginEnds => ({ earliest: new Date(NOW + ms).toISOString(), latest: new Date(NOW + ms + 3 * DAY).toISOString(), estimated: false })
    expect(loginEndsSoon(at(7 * DAY), NOW)).toBe(true)
    expect(loginEndsSoon(at(7 * DAY + 1000), NOW)).toBe(false)
    expect(loginEndsSoon(at(-DAY), NOW)).toBe(true)
    expect(loginEndsSoon(null, NOW)).toBe(false)
    expect(loginEndsSoon(undefined, NOW)).toBe(false)
  })
})

describe("the account drawer", () => {
  async function drawer(over: Partial<Account>) {
    const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    const account = { ...accounts.find((a) => a.id === "cc-max-2")!, ...over }
    const [onClose, onSignin] = [vi.fn(), vi.fn()]
    render(<AccountDrawer account={account} cap={undefined} now={NOW} onClose={onClose} onSignin={onSignin} onRename={() => {}} />)
    return { account, onClose, onSignin, dialog: await screen.findByRole("dialog") }
  }
  const again = (d: HTMLElement) => within(d).queryByRole("button", { name: "Sign in again to Claude Max #2" })

  test("one row says when, and far from it there is nothing to do", async () => {
    const { dialog } = await drawer({ login_ends: ends(20, 23, false) })
    const row = within(dialog).getByText("Login ends").closest("div")!
    expect(row).toHaveTextContent(/^Login ends22–25 Jan$/)
    expect(again(dialog)).toBeNull()
  })

  test("within a week it offers to sign in again", async () => {
    const { account, onClose, onSignin, dialog } = await drawer({ login_ends: ends(7, 10) })
    expect(within(dialog).getByText("9–12 Jan · estimated")).toBeInTheDocument()
    await userEvent.setup().click(again(dialog)!)
    expect(onClose).toHaveBeenCalledOnce()
    expect(onSignin).toHaveBeenCalledExactlyOnceWith(account)
  })

  test.each([null, undefined])("without a date (%s) there is no row and no button", async (login_ends) => {
    const { dialog } = await drawer({ login_ends })
    expect(within(dialog).queryByText("Login ends")).toBeNull()
    expect(again(dialog)).toBeNull()
  })

  test("an account that needs a sign-in has that one button", async () => {
    const { dialog } = await drawer({ login_ends: null, needs_signin: true })
    expect(within(dialog).getByRole("button", { name: "Sign in Claude Max #2" })).toBeInTheDocument()
    expect(again(dialog)).toBeNull()
  })
})

describe("the overview alert", () => {
  async function overview(accounts: string[]): Promise<OverviewResponse> {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const others = ov.summary.attention.filter((a) => a.kind !== "logins_ending")
    const item: LoginsEndingAttention = { kind: "logins_ending", provider: "claude_code", accounts, ...ends(7, 12) }
    return { ...ov, summary: { ...ov.summary, attention: accounts.length ? [item, ...others] : others } }
  }
  const alertsOf = (ov: OverviewResponse) => overviewAlerts(ov, ov.capacity!, [], 20).shown

  test("one account is named and goes straight to its sign-in", async () => {
    expect(alertsOf(await overview(["cc-max-1"])).find((a) => a.key === "logins")).toMatchObject({
      text: "Claude Max #1 login ends soon",
      detail: "9–14 Jan · estimated",
      to: "/accounts?signin=cc-max-1",
      action: "Sign in again",
    })
  })

  test("many accounts share one alert, below what is out now", async () => {
    const many = Array.from({ length: 29 }, (_, i) => `cc-${i}`)
    const all = alertsOf(await overview(many))
    expect(all.filter((a) => a.key === "logins")).toMatchObject([{ text: "29 Claude logins end soon", detail: "9–14 Jan · estimated", to: "/accounts", action: "Open accounts" }])
    const keys = all.map((a) => a.key.replace(/^drain-.*/, "drain"))
    expect(keys).toEqual(["signin", "verify", "drain", "health", "logins", "locked"])
  })

  test("the other alerts stay as they are", async () => {
    const without = alertsOf(await overview([]))
    expect(without.some((a) => a.key === "logins")).toBe(false)
    expect(alertsOf(await overview(["cc-max-1", "cc-max-3"])).filter((a) => a.key !== "logins")).toEqual(without)
  })

  test("it is a warning in ink, and every other alert keeps its Signal dot", async () => {
    render(<Overview />)
    await userEvent.setup().click(await screen.findByRole("button", { name: "Show 3 more alerts" }))
    const row = (await screen.findByText("3 Claude logins end soon")).closest(".attn")!
    expect(row.querySelector(".dot")).not.toHaveClass("dot-sig")
    const others = [...document.querySelectorAll(".attn")].filter((r) => r !== row)
    expect(others).toHaveLength(5)
    for (const r of others) expect(r.querySelector(".dot")).toHaveClass("dot-sig")
  })

  test("the demo shows it, and the navigation badge counts only accounts that need something", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const needing = ov.accounts.filter((a) => a.enabled && (a.needs_signin || a.validation_required || a.account_health?.state === "broken" || a.account_health?.state === "suspect"))
    expect(ov.summary.headline).toContain("3 accounts need sign-in")
    const soon = ov.summary.attention.flatMap((a) => (a.kind === "logins_ending" ? a.accounts : []))
    expect(soon).toEqual(["cc-max-1", "cc-max-3", "cc-max-5"])
    expect(needing.map((a) => a.id)).not.toEqual(expect.arrayContaining([soon[0]]))
    render(<Shell theme="light" setTheme={() => {}} passwordMode={false} onSignedOut={() => {}} />)
    await userEvent.setup().click(await screen.findByRole("button", { name: "Show 3 more alerts" }))
    expect(await screen.findByText("3 Claude logins end soon")).toBeInTheDocument()
    expect((await screen.findAllByLabelText(`${needing.length} accounts need attention`)).length).toBeGreaterThan(0)
  })
})

describe("the activity log", () => {
  test("logins that end soon are a warning; a needed sign-in still takes Signal", async () => {
    const alert = { kind: "signin_alert", severity: "warn" } as const
    expect(eventTone({ ...alert, detail: { accounts: ["cc-max-1"], login_ends: ends(7, 10) } })).toBe("warn")
    expect(eventTone(alert)).toBe("crit")
    expect(eventTone({ ...alert, detail: null })).toBe("crit")
    render(<ActivityLog now={Date.now()} limit={50} label="Recent activity" />)
    const line = (await screen.findByText(/^3 Claude logins end /)).closest("li")!
    expect(line).toHaveClass("ev-warn")
    expect(line).not.toHaveTextContent("Needs attention")
    expect(screen.getByText(/Claude Max #4 needs to be signed in again/).closest("li")).toHaveClass("ev-crit")
  })
})
