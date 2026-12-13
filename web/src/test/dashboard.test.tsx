import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { demoFetch } from "../api/demo"
import type { Account, AccountCapacity, DetailedForecast, OverviewResponse, QuotaBucket, Runway } from "../api/types"
import {
  deriveAccountCapacity,
  deriveProviderCapacity,
  deriveSnapshot,
  isStale,
  poolSegments,
  scopeDivergence,
  shortFill,
  wallSections,
  weekFill,
} from "../lib/capacity"
import { Accounts } from "../views/Accounts"
import { Forecast, forecastPath, wasteDollars } from "../views/Forecast"
import { Overview, overviewAlerts } from "../views/Overview"
import { Usage } from "../views/Usage"
import { stubFetchWithDemo, type Call } from "./fetch-demo"
import { readFileSync } from "node:fs"

// Held in a variable so Vite leaves `new URL(…, import.meta.url)` alone (see brand-assets.test.tsx).
const HERE = import.meta.url

const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h: number): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null })

function acct(id: string, label: string, buckets: QuotaBucket[], over: Partial<Account> = {}): Account {
  return {
    id,
    provider: "claude_code",
    label,
    plan_tier: "pro",
    enabled: true,
    http_oauth_enabled: false,
    http_oauth_supported: true,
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

// The bug case: one account with a full 5h window over half a week, one with its week spent.
const spentWeek = acct("a1", "Alpha", [bucket("five_hour", 0, 3), bucket("seven_day", 100, 50)])
const fullFive = acct("a2", "Beta", [bucket("five_hour", 100, 2), bucket("seven_day", 50, 90)])

let calls: Call[]
beforeEach(() => {
  calls = stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => vi.unstubAllGlobals())

const text = () => document.body.textContent ?? ""
const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|mutex)\b/

describe("AC-1: trapped capacity is never averaged away", () => {
  test("usable now is bounded by every window; weekly room behind a full 5h window is trapped", () => {
    const a1 = deriveAccountCapacity(spentWeek, NOW)
    const a2 = deriveAccountCapacity(fullFive, NOW)
    expect(a1).toMatchObject({ state: "week_spent", usable_now_pct: 0, trapped_week_pct: 0 })
    expect(a2).toMatchObject({ state: "waiting_5h", usable_now_pct: 0, trapped_week_pct: 50 })
    const pool = deriveProviderCapacity("claude_code", [a1, a2])
    expect(pool).toMatchObject({ usable_now_pct: 0, week_left_pct: 25, trapped_week_pct: 25 })
    expect(pool.next_unlock?.account_id).toBe("a2")
    // Zero solid ink on every bar.
    for (const a of [a1, a2]) {
      expect(weekFill(a).solid).toBe(0)
      expect(shortFill(a)!.solid).toBe(0)
    }
    expect(weekFill(a2).hatched).toBe(50)
  })

  test("the overview says 0% until the unlock and draws no solid ink", async () => {
    const demo = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const runway: Runway[] = [{ ...demo.summary.runway.find((r) => r.provider === "claude_code")! }]
    const accounts = [spentWeek, fullFive]
    const ov: OverviewResponse = {
      summary: { ...demo.summary, runway, attention: [] },
      accounts,
      capacity: deriveSnapshot(accounts, runway, NOW),
      next_up: [],
    }
    calls = stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/providers": { providers: [] } })
    render(<Overview />)
    const lead = await screen.findByRole("heading", { level: 2, name: /^0% Claude usable until \S+/ })
    expect(lead).not.toHaveTextContent(/\d+\.\d+ days/)
    const block = screen.getByRole("region", { name: "Claude Code" })
    expect(block.querySelectorAll(".cap-s")).toHaveLength(0)
    const week = block.querySelector(".strip-week")!
    const segs = [...week.querySelectorAll<HTMLElement>(".seg")]
    expect(segs.map((s) => Number(s.style.flexGrow))).toEqual([0.5, 0.5])
    expect(segs[0]!.querySelector(".cap-h")).toBeNull()
    expect(segs[1]!.querySelector<HTMLElement>(".cap-h")!.style.width).toBe("50%")
    expect(within(block).getByText("Trapped").nextElementSibling).toHaveTextContent("25%")
    await act(async () => {})
  })

  test("no pooled-bucket averaging is left in the portal", () => {
    const sources = import.meta.glob<string>("../{api,components,lib,views}/**/*.{ts,tsx}", { query: "?raw", import: "default", eager: true })
    expect(Object.keys(sources).length).toBeGreaterThan(10)
    for (const [file, src] of Object.entries(sources)) expect(src, file).not.toMatch(/pooledBuckets/)
  })
})

describe("AC-2: Direction C and clean copy", () => {
  test("the stylesheet adds no colour outside the design tokens", () => {
    // Read from disk: the test runner hands CSS imports back empty.
    const css = new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
    expect(css.length).toBeGreaterThan(1000)
    const allowed = new Set([
      "#121311", "#1d1e1b", "#2a2b27", "#34352f", "#3d3e38", "#5a5c54", "#6b6d64", "#8a8c83", "#9fa197",
      "#bdbdb4", "#c42b08", "#d0d0c8", "#d9d9d2", "#dcdcd5", "#e7e7e2", "#f4f4f1", "#ff4019",
    ])
    const used = new Set((css.match(/#[0-9a-f]{3,8}\b/gi) ?? []).map((c) => c.toLowerCase()))
    for (const c of used) expect(allowed, c).toContain(c)
    // The hatch is drawn with existing tokens only.
    expect(css).toMatch(/\.cap-h \{[^}]*var\(--mu\)/)
    expect(css).toMatch(/\.cap-now \{\s*height: 6px;/)
    expect(css).toMatch(/\.cap-week \{\s*height: 8px;/)
  })

  test("no protocol jargon on the redesigned screens", async () => {
    const ready: Array<[typeof Overview, () => Promise<unknown>]> = [
      [Overview, () => screen.findByRole("region", { name: "Codex" })],
      [Accounts, () => screen.findByRole("region", { name: "Codex" })],
      [Forecast, () => screen.findByRole("slider")],
      [Usage, () => screen.findByRole("heading", { level: 2, name: /^Saved/ })],
    ]
    for (const [View, loaded] of ready) {
      const { unmount } = render(<View />)
      await loaded()
      await act(async () => {})
      expect(text()).not.toMatch(JARGON)
      unmount()
    }
  })

  test("the four state glyphs carry plain words", async () => {
    render(<Overview />)
    await screen.findByRole("region", { name: "Codex" })
    const words = [...document.querySelectorAll(".st")].map((e) => e.textContent)
    expect(words).toEqual(expect.arrayContaining(["●Ready", "◐Waiting on 5h", "○Week spent", "⊘Needs sign-in"]))
    expect(words.some((w) => w === "●ReadyLow")).toBe(true)
  })
})

describe("AC-3: rows, Wall mode and the account drawer", () => {
  test("flat rows show scoped divergence only where a model group is spent", async () => {
    render(<Overview />)
    const claude = await screen.findByRole("region", { name: "Claude Code" })
    const row = (id: string) => claude.querySelector<HTMLElement>(`.arow2[data-account="${id}"]`)!
    expect(row("cc-max-5")).toHaveTextContent("Opus spent · Sonnet, Fable ready")
    expect(row("cc-max-1")).not.toHaveTextContent(/spent/)
    // Stale snapshots are muted with their age.
    expect(row("cc-max-3")).toHaveClass("stale")
    expect(row("cc-max-3")).toHaveTextContent(/Checked 40m ago/)
    expect(row("cc-max-1")).not.toHaveClass("stale")
    // One action per row.
    expect(within(row("cc-max-4")).getByRole("button", { name: "Sign in Claude Max #4" })).toBeInTheDocument()
    expect(within(row("cc-max-1")).getAllByRole("button")).toHaveLength(2)
  })

  test("a provider over 12 accounts opens as a Wall grouped by state, with a List toggle", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    const ag = await screen.findByRole("region", { name: "Antigravity" })
    const layout = within(ag).getByRole("radiogroup", { name: "Antigravity layout" })
    expect(within(layout).getByRole("radio", { name: "Wall" })).toBeChecked()
    const ready = within(ag).getByRole("button", { name: /^Antigravity Ready, \d+ accounts/ })
    expect(ready).toHaveAttribute("aria-expanded", "true")
    expect(within(ag).getByRole("button", { name: /^Antigravity Needs sign-in or locked/ })).toHaveAttribute("aria-expanded", "true")
    const waiting = within(ag).getByRole("button", { name: /^Antigravity Waiting/ })
    expect(waiting).toHaveAttribute("aria-expanded", "false")
    expect(waiting).toHaveTextContent(/first back/)
    expect(within(ag).getByRole("button", { name: /^Antigravity Week spent/ })).toHaveAttribute("aria-expanded", "false")
    await user.click(within(layout).getByRole("radio", { name: "List" }))
    expect(ag.querySelectorAll(".arow2")).toHaveLength(16)
    // Small providers stay as plain lists.
    expect(within(screen.getByRole("region", { name: "Claude Code" })).queryByRole("radiogroup")).toBeNull()
  })

  test("wall sections follow the four states", () => {
    const caps = [
      { account_id: "r", state: "ready", unlock_at: null },
      { account_id: "w", state: "waiting_5h", unlock_at: inH(2) },
      { account_id: "w2", state: "waiting_5h", unlock_at: inH(1) },
      { account_id: "s", state: "week_spent", unlock_at: inH(30) },
      { account_id: "b", state: "needs_signin", unlock_at: null },
      { account_id: "l", state: "locked", unlock_at: inH(0.5) },
    ] as AccountCapacity[]
    const s = wallSections(caps, NOW)
    expect(s.map((x) => [x.key, x.accounts.length, x.open])).toEqual([
      ["ready", 1, true],
      ["waiting", 2, false],
      ["spent", 1, false],
      ["blocked", 2, true],
    ])
    expect(s[1]!.soonest).toBe(inH(1))
  })

  test("the drawer shows every bucket, poll age, capacity source, grants and actions", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    await user.click(await screen.findByRole("button", { name: "Claude Max #5 details" }))
    const drawer = await screen.findByRole("dialog", { name: "Claude Max #5" })
    expect(drawer).toHaveClass("acct-drawer")
    for (const l of ["5 hour", "Weekly", "Opus weekly", "Sonnet weekly", "Fable weekly", "Last poll", "Measured from use", "Banked resets", "Actions"]) {
      expect(within(drawer).getAllByText(l).length).toBeGreaterThan(0)
    }
    expect(within(drawer).getByRole("button", { name: "Use reset: Fable reset on Claude Max #5" })).toBeDisabled()
    expect(within(drawer).getByRole("switch", { name: "Enable Claude Max #5" })).toBeChecked()
    await user.click(within(drawer).getByRole("button", { name: "Close" }))
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull())
  })

  test("locks and last errors read in plain words", async () => {
    const user = userEvent.setup()
    render(<Accounts />)
    await user.click(await screen.findByRole("button", { name: "Antigravity Ultra #2 details" }))
    const drawer = await screen.findByRole("dialog", { name: "Antigravity Ultra #2" })
    expect(within(drawer).getByText("Needs verification with the provider")).toBeInTheDocument()
    expect(within(drawer).queryByText("VALIDATION_REQUIRED")).toBeNull()
  })

  test("pool segments line up by plan weight on both strips", () => {
    const big = deriveAccountCapacity(acct("x", "X", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)], { plan_tier: "max_20x" }), NOW)
    const small = deriveAccountCapacity(acct("y", "Y", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)]), NOW)
    const segs = poolSegments([big, small])
    expect(segs.map((s) => s.share)).toEqual([20 / 21, 1 / 21])
  })

  test("staleness and divergence helpers", () => {
    expect(isStale(inH(-0.3), NOW)).toBe(true)
    expect(isStale(inH(-0.2), NOW)).toBe(false)
    const ok = deriveAccountCapacity(acct("z", "Z", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50), bucket("scoped_weekly:fable", 20, 50)]), NOW)
    expect(scopeDivergence(ok)).toBeNull()
  })
})

describe("AC-4: Forecast and the /resets alias", () => {
  test("/forecast and /resets both open Forecast", async () => {
    for (const path of ["/forecast", "/resets"]) {
      window.history.replaceState(null, "", path)
      const { unmount } = render(<App />)
      const nav = await screen.findByRole("navigation", { name: "Main" })
      expect(within(nav).getByRole("link", { name: "Forecast" })).toHaveAttribute("aria-current", "page")
      expect(await screen.findByRole("heading", { level: 1, name: "Forecast" })).toBeInTheDocument()
      await act(async () => {})
      unmount()
    }
  })

  test("horizon, provider and group filters drive the request", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    expect(calls.some((c) => c.url === "/api/forecast?horizon_hours=168")).toBe(true)
    await user.click(screen.getByRole("radio", { name: "48h" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/forecast?horizon_hours=48")).toBe(true))
    expect(forecastPath("24", "codex", "all")).toBe("/api/forecast?horizon_hours=24&provider=codex")
    expect(forecastPath("336", "all", "gemini")).toBe("/api/forecast?horizon_hours=336&group=gemini")
  })

  test("the chart scrubs by keyboard and the outcome strip and swimlanes share its axis", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    const slider = await screen.findByRole("slider")
    slider.focus()
    await user.keyboard("{End}")
    expect(slider.getAttribute("aria-valuenow")).toBe(String(Number(slider.getAttribute("aria-valuemax"))))
    expect(slider.getAttribute("aria-valuetext")).toMatch(/usable · .* demand · (Covered|Tight|Paid API|Unserved|Idle) · \d+ ready/)
    expect(document.querySelectorAll(".fchart .oc").length).toBe(168)
    expect(document.querySelector(".fchart .series")).not.toBeNull()
    expect(screen.getByRole("img", { name: /accounts over the next 168 hours/ })).toBeInTheDocument()
    expect(screen.getByRole("heading", { level: 3, name: "Next unlocks" }).closest(".show-phone")).not.toBeNull()
  })

  test("waste risk hides dollars for an estimated tier", async () => {
    const user = userEvent.setup()
    const base = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    const risk = { account_id: "x", provider: "claude_code" as const, group: null, resets_at: inH(30), predicted_unused_pct: 40 }
    calls = stubFetchWithDemo({
      "GET /api/forecast": {
        ...base,
        waste_risks: [
          { ...risk, account_label: "Measured acct", predicted_unused_usd: 30, calibrated: true },
          { ...risk, account_id: "y", account_label: "Estimated acct", predicted_unused_usd: 12, calibrated: false },
        ],
      },
    })
    render(<Forecast />)
    await user.click(await screen.findByRole("tab", { name: "Waste risk" }))
    const measured = (await screen.findByText("Measured acct")).closest(".row")!
    const estimated = screen.getByText("Estimated acct").closest(".row")!
    expect(measured).toHaveTextContent("~$30 est.")
    expect(estimated).not.toHaveTextContent("$")
    expect(wasteDollars({ calibrated: false, predicted_unused_usd: 99 })).toBeNull()
  })

  test("paid API and model groups tabs", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await user.click(await screen.findByRole("tab", { name: "Paid API" }))
    expect(await screen.findByText("Saved by resets")).toBeInTheDocument()
    expect(screen.getAllByText("Today (UTC)").length).toBeGreaterThan(0)
    await user.click(screen.getByRole("tab", { name: "Model groups" }))
    await user.click(await screen.findByRole("button", { name: "Chart Gemini on Antigravity" }))
    await waitFor(() => expect(calls.some((c) => c.url.includes("group=gemini"))).toBe(true))
  })

  test("banked-reset policy controls stay on the screen", async () => {
    render(<Forecast />)
    expect(await screen.findByRole("radiogroup", { name: "Policy for Claude Code" })).toBeInTheDocument()
    expect(screen.getByRole("switch", { name: "Auto-consume" })).toBeInTheDocument()
  })
})

describe("AC-5: usage over time", () => {
  test("stacked bars by account, model or provider with a cache-hit line and the saved headline", async () => {
    const user = userEvent.setup()
    render(<Usage />)
    const lead = await screen.findByRole("heading", { level: 2, name: /^Saved \$[\d,.]+ vs API prices$/ })
    expect(lead.querySelector(".hit")).toHaveTextContent(/^\$/)
    await waitFor(() => expect(document.querySelectorAll(".uchart .useg").length).toBeGreaterThan(24))
    expect(document.querySelector(".uchart .cache-ln")).not.toBeNull()
    expect(calls.some((c) => c.url === "/api/usage/series?hours=24&group=target")).toBe(true)
    await user.click(screen.getByRole("radio", { name: "Model" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/usage/series?hours=24&group=model")).toBe(true))
    await waitFor(() => expect(document.querySelector(".uchart .legend")).toHaveTextContent("claude-opus-5-5"))
    await user.click(screen.getByRole("radio", { name: "30d" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/usage/series?hours=720&group=model")).toBe(true))
    expect(await screen.findByRole("slider", { name: /per day, last 30 days/ })).toBeInTheDocument()
  })
})

describe("Overview alerts", () => {
  test("at most three, sign-ins grouped, with the reset advice and next-up strip", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const alerts = overviewAlerts(ov, ov.capacity!, [])
    expect(alerts.shown.map((a) => a.text)).toEqual(["3 accounts need sign-in", "Antigravity Ultra #2 needs verification", "Antigravity Ultra #12 is locked"])
    render(<Overview />)
    const advice = await screen.findByRole("region", { name: "Reset advice" })
    expect(advice).toHaveTextContent("Use Week restart on OpenAI Pro #1 now")
    const next = screen.getByRole("region", { name: "Next up" })
    expect(next).toHaveTextContent(/gpt-6-astra→OpenAI API/)
    expect(next).toHaveTextContent(/skipped OpenAI Pro #2 \(weekly cap spent, back /)
    expect(screen.getByText("Paid API, 24h").nextElementSibling).toHaveTextContent("$25.35")
  })
})
