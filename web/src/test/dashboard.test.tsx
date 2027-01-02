import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest"
import { App } from "../App"
import { demoFetch } from "../api/demo"
import type { Account, AccountCapacity, AccountGrant, DetailedForecast, ModelGroupCapacity, OverviewResponse, QuotaBucket, Recommendation, ResetsResponse, Runway } from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { AccountList, AccountRow, ProviderHead } from "../components/Capacity"
import { LANE_WORD, Swimlanes } from "../components/ForecastChart"
import {
  deriveAccountCapacity,
  deriveProviderCapacity,
  deriveSnapshot,
  isStale,
  leadSentence,
  poolSegments,
  scopeDivergence,
  shortFill,
  wallSections,
  weekFill,
} from "../lib/capacity"
import { ago } from "../lib/format"
import { focusRecommendation, givesBackWeekly, resetEffect, resetOutlook } from "../lib/resets"
import { Accounts } from "../views/Accounts"
import { Forecast, forecastPath, groupAfterProvider, groupsFor, mergeCatalog, wasteDollars } from "../views/Forecast"
import { Overview, overviewAlerts } from "../views/Overview"
import { Usage } from "../views/Usage"
import { openWallGroups, showList, stubFetchWithDemo, type Call } from "./fetch-demo"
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
    // Both account rows on screen, so the check covers their bars as well as the pool strips.
    await showList("Claude Code")
    expect(block.querySelectorAll(".arow2")).toHaveLength(2)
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

  test("no type is set below the 12px floor", () => {
    const css = new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
    // Every `font-size:` and `font:` value, comments stripped so prose can't hide or fake a rule.
    const decls = [...css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/(?:^|[;{\s])(font-size|font)\s*:\s*([^;}]+)/g)]
    expect(decls.length).toBeGreaterThan(50)
    const tooSmall: string[] = []
    for (const [, prop = "", value = ""] of decls) {
      // In the `font` shorthand the size is the first length before any `/line-height`.
      const size = prop === "font-size" ? value : (value.split("/")[0] ?? "")
      for (const [, n = "", unit = ""] of size.matchAll(/(\d*\.?\d+)(px|rem|em)\b/g)) {
        const px = unit === "px" ? Number(n) : Number(n) * 16
        if (px < 12) tooSmall.push(`${prop}: ${value.trim()}`)
      }
    }
    expect(tooSmall).toEqual([])
    // The phone tab-bar badge matches the desktop nav badge.
    expect(css).toMatch(/\.tab \.count \{[^}]*font: 600 12px\/18px var\(--sans\);/)
  })

  test("every phone and coarse-pointer control reaches a 44x44 hit box", () => {
    const css = new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname))).replace(/\/\*[\s\S]*?\*\//g, "")
    // Splits the sheet into the top level and the bodies of each `@media <query>` block.
    const blocks = (query: string | null): string => {
      let top = ""
      const inner: string[] = []
      let i = 0
      while (i < css.length) {
        const at = css.indexOf("@", i)
        if (at < 0) {
          top += css.slice(i)
          break
        }
        top += css.slice(i, at)
        const open = css.indexOf("{", at)
        const semi = css.indexOf(";", at)
        if (semi >= 0 && semi < open) {
          // A statement at-rule such as `@layer x;` has no block.
          i = semi + 1
          continue
        }
        let depth = 1
        let j = open + 1
        while (depth > 0 && j < css.length) {
          if (css[j] === "{") depth++
          else if (css[j] === "}") depth--
          j++
        }
        if (query && css.slice(at, open).trim() === `@media ${query}`) inner.push(css.slice(open + 1, j - 1))
        i = j
      }
      return query ? inner.join("\n") : top
    }
    // The last value a selector gets for a property in that scope (later rules win at equal specificity).
    const decl = (scope: string, selector: string, prop: string): string | undefined => {
      let value: string | undefined
      for (const [, sel = "", body = ""] of scope.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
        if (!sel.split(",").some((s) => s.trim() === selector)) continue
        for (const [, p = "", v = ""] of body.matchAll(/([a-z-]+)\s*:\s*([^;]+);/g)) if (p === prop) value = v.trim()
      }
      return value
    }
    const px = (v: string | undefined): number => {
      expect(v, "missing length").toMatch(/^-?\d+(\.\d+)?px$|^0$/)
      return Number.parseFloat(v!)
    }
    // CSS `inset` shorthand to how far the box grows vertically and horizontally.
    // `from` names the selector whose rule draws the box when a modifier only moves its edges.
    const grow = (scope: string, selector: string, from = selector): { y: number; x: number } => {
      expect(decl(scope, `${from}::after`, "content"), `${from}::after content`).toBe('""')
      expect(decl(scope, `${from}::after`, "position"), `${from}::after position`).toBe("absolute")
      const parts = (decl(scope, `${selector}::after`, "inset") ?? "").split(/\s+/).map(px)
      const [t = 0, r = t, b = t, l = r] = parts
      return { y: 0 - (t + b), x: 0 - (r + l) }
    }
    const top = blocks(null)
    const phone = blocks("(max-width: 768px)")
    const coarse = blocks("(pointer: coarse) and (min-width: 769px)")
    // Border-box sizing puts a control's border inside its height, and its ::after insets from the
    // padding edge, so a bordered control's hit box is height - 2 * border + growth tall.
    expect(top).toMatch(/\*,\s*\*::before,\s*\*::after\s*\{[^}]*box-sizing: border-box;/)
    const border = (selector: string): number => {
      const v = decl(top, selector, "border")
      expect(v, `${selector} border`).toBeDefined()
      return v === "0" ? 0 : px(v!.split(/\s+/)[0])
    }
    const hit = (height: number, b: number, growth: number): number => height - 2 * b + growth
    // How far a hit box reaches past the control's outer (border) edge on each side.
    const over = (growth: number, b: number): number => growth / 2 - b
    expect(phone.length).toBeGreaterThan(1000)
    expect(coarse.length).toBeGreaterThan(200)

    // Phone: the controls themselves are 44px boxes.
    for (const sel of [
      ".btn",
      ".btn-sm",
      ".btn-lg",
      '[data-slot="segmented-control-item"]',
      '[data-slot="segmented-control"].sm [data-slot="segmented-control-item"]',
      ".guides [data-slot=\"tabs-tab\"]",
      ".ftabs [data-slot=\"tabs-tab\"]",
      '[data-slot="toggle"]',
    ]) {
      expect(decl(phone, sel, "min-width"), `${sel} min-width`).toBe("44px")
      expect(decl(phone, sel, "height"), `${sel} height`).toBe("44px")
    }
    expect(decl(phone, ".btn-icon", "width")).toBe("44px")
    for (const sel of ['[data-slot="select-trigger"].sm', '[data-slot="collapsible-trigger"]', ".nav a", '[data-slot="input"]'])
      expect(decl(phone, sel, "height"), `${sel} height`).toBe("44px")
    expect(decl(phone, ".tab", "min-width")).toBe("44px")
    for (const sel of [".switch-row", '[data-slot="select-item"]', ".a-open"])
      expect(px(decl(phone, sel, "min-height")), `${sel} min-height`).toBeGreaterThanOrEqual(44)
    for (const sel of ['[data-slot="password-input-control"]', '[data-slot="number-input-control"]'])
      expect(decl(phone, sel, "height"), `${sel} height`).toBe("44px")
    expect(decl(phone, ".a-open", "min-width")).toBe("44px")
    // The password toggle sits inside the field border; its hit box makes up the difference.
    const toggle = '[data-slot="password-input-toggle"]'
    expect(decl(phone, toggle, "min-width")).toBe("44px")
    expect(px(decl(phone, toggle, "height")) + grow(phone, toggle).y).toBeGreaterThanOrEqual(44)
    // The switch keeps its 34x20 pill and gains an invisible 44x44 hit box, at both scopes.
    const sw = '[data-slot="switch"]'
    expect(decl(top, sw, "width")).toBe("34px")
    expect(decl(top, sw, "height")).toBe("20px")
    expect(decl(top, sw, "position")).toBe("relative")
    for (const scope of [phone, coarse]) {
      const g = grow(scope, sw)
      expect(34 + g.x).toBeGreaterThanOrEqual(44)
      expect(20 + g.y).toBeGreaterThanOrEqual(44)
    }
    expect(16 + grow(phone, ".mb-more").y).toBeGreaterThanOrEqual(44)

    // Coarse pointers at desktop widths: desktop look, 44x44 hit boxes that never overlap a neighbour.
    const seg = '[data-slot="segmented-control-item"]'
    expect(decl(coarse, seg, "min-width")).toBe("44px")
    expect(decl(coarse, seg, "position")).toBe("relative")
    expect(grow(coarse, seg).x).toBe(0)
    expect(px(decl(top, '[data-slot="segmented-control"].sm [data-slot="segmented-control-item"]', "height")) + grow(coarse, seg).y).toBeGreaterThanOrEqual(44)
    expect(decl(coarse, ".btn:not(.btn-icon)", "min-width")).toBe("44px")
    const btnSm = px(decl(top, ".btn-sm", "height"))
    expect(border(".btn")).toBe(0)
    expect(hit(btnSm, border(".btn"), grow(coarse, ".btn").y)).toBeGreaterThanOrEqual(44)
    // Bordered buttons (Sign out, Set password, Delete) grow past the border too, and their rule
    // follows the grouped .btn::after so it wins the cascade.
    for (const mod of [".btn-line", ".btn-danger"]) {
      expect(border(mod), `${mod} border`).toBe(1)
      expect(hit(btnSm, border(mod), grow(coarse, mod, ".btn").y), `.btn-sm${mod} hit height`).toBeGreaterThanOrEqual(44)
      expect(coarse.indexOf(`${mod}::after`), `${mod}::after after .btn::after`).toBeGreaterThan(coarse.lastIndexOf(".btn::after"))
    }
    expect(px(decl(top, ".btn-icon", "width")) + grow(coarse, ".btn-icon", ".btn").x).toBeGreaterThanOrEqual(44)
    expect(decl(coarse, ".nav a", "position")).toBe("relative")
    expect(px(decl(top, ".nav a", "height")) + grow(coarse, ".nav a").y).toBeGreaterThanOrEqual(44)
    expect(px(decl(coarse, ".nav", "gap"))).toBeGreaterThanOrEqual(grow(coarse, ".nav a").y)
    for (const tabs of [".guides", ".ftabs"]) {
      const sel = `${tabs} [data-slot="tabs-tab"]`
      expect(decl(coarse, sel, "min-width"), `${sel} min-width`).toBe("44px")
      expect(decl(coarse, sel, "position"), `${sel} position`).toBe("relative")
      expect(px(decl(top, sel, "height")) + grow(coarse, sel).y).toBeGreaterThanOrEqual(44)
    }
    // Wrapped guide tabs: a row gap at least the two facing hit-box overhangs, so rows never share a strip.
    const guideTab = '.guides [data-slot="tabs-tab"]'
    expect(px(decl(coarse, ".guide-tabs", "row-gap"))).toBeGreaterThanOrEqual(grow(coarse, guideTab).y)
    // Text fields grow to 44px (inputs take no ::after); the password toggle fills the field inside its border.
    for (const sel of ['[data-slot="input"]', '[data-slot="password-input-control"]', '[data-slot="number-input-control"]'])
      expect(decl(coarse, sel, "height"), `coarse ${sel} height`).toBe("44px")
    expect(decl(coarse, toggle, "min-width")).toBe("44px")
    expect(decl(coarse, toggle, "top")).toBe("1px")
    expect(decl(coarse, toggle, "right")).toBe("1px")
    expect(decl(coarse, toggle, "height")).toBe("42px")
    expect(decl(coarse, `${toggle}::after`, "inset")).toBe("-1px")
    expect(px(decl(coarse, toggle, "height")) + grow(coarse, toggle).y).toBeGreaterThanOrEqual(44)
    expect(decl(coarse, '[data-slot="select-item"]', "min-height")).toBe("44px")
    // Route-editor toggles: 44x44 hit boxes that grow only vertically, and wrapped rows far enough apart.
    const tg = '[data-slot="toggle"]'
    expect(decl(top, tg, "height")).toBe("28px")
    expect(border(tg)).toBe(1)
    expect(decl(coarse, tg, "min-width")).toBe("44px")
    expect(decl(coarse, tg, "position")).toBe("relative")
    expect(grow(coarse, tg).x).toBe(0)
    expect(hit(px(decl(top, tg, "height")), border(tg), grow(coarse, tg).y)).toBeGreaterThanOrEqual(44)
    const tgOver = over(grow(coarse, tg).y, border(tg))
    const pillsGap = px(decl(coarse, ".pills", "row-gap"))
    expect(pillsGap).toBeGreaterThanOrEqual(2 * tgOver)
    // The tier's segmented control shares the row: its item box overhangs the control's own padding.
    const segOver = grow(coarse, seg).y / 2 - px(decl(top, '[data-slot="segmented-control"]', "padding"))
    expect(pillsGap).toBeGreaterThanOrEqual(segOver + tgOver)
    // The first row clears the tier header's Strategy picker and Remove button above it.
    const st = '[data-slot="select-trigger"]'
    const headerOver = Math.max(over(grow(coarse, st).y, border(st)), over(grow(coarse, ".btn").y, border(".btn")))
    expect(px(decl(coarse, ".pills", "margin-top"))).toBeGreaterThanOrEqual(headerOver + tgOver)
    expect(decl(coarse, ".a-open", "min-width")).toBe("44px")
    expect(border(st)).toBe(1)
    expect(hit(px(decl(top, `${st}.sm`, "height")), border(st), grow(coarse, st).y)).toBeGreaterThanOrEqual(44)
    for (const sel of [".switch-row", ".a-open"]) expect(decl(coarse, sel, "min-height"), `${sel} min-height`).toBe("44px")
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
    await openWallGroups()
    const words = [...document.querySelectorAll(".st")].map((e) => e.textContent)
    expect(words).toEqual(expect.arrayContaining(["●Ready", "◐Waiting on 5h", "○Week spent", "⊘Needs sign-in"]))
    expect(words.some((w) => w === "●ReadyLow")).toBe(true)
  })
})

describe("AC-3: rows, Wall mode and the account drawer", () => {
  test("flat rows show scoped divergence only where a model group is spent", async () => {
    // The demo dates its data once, as this file loads. Hold the clock there, or "40m ago" turns 41 after 18 s.
    vi.useFakeTimers({ toFake: ["Date"], now: NOW })
    onTestFinished(() => void vi.useRealTimers())
    render(<Overview />)
    const claude = await screen.findByRole("region", { name: "Claude Code" })
    await showList("Claude Code")
    const row = (id: string) => claude.querySelector<HTMLElement>(`.arow2[data-account="${id}"]`)!
    expect(row("cc-max-5")).toHaveTextContent("Opus spent · Sonnet, Fable ready")
    expect(row("cc-max-1")).not.toHaveTextContent(/spent/)
    // Stale snapshots are muted with their age.
    // Stale rows carry their own modifier, never the reload banner's `.stale` class (its margin and 13px type).
    expect(row("cc-max-3")).toHaveClass("arow2", "is-stale")
    expect(row("cc-max-3")).not.toHaveClass("stale")
    expect(row("cc-max-3")).toHaveTextContent(/Checked 40m ago/)
    expect(row("cc-max-1")).not.toHaveClass("is-stale")
    // One action per row.
    expect(within(row("cc-max-4")).getByRole("button", { name: "Sign in Claude Max #4" })).toBeInTheDocument()
    expect(within(row("cc-max-1")).getAllByRole("button")).toHaveLength(2)
  })

  test("a large provider opens as a Wall grouped by state, with a List toggle", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    // Antigravity is two pools: its Gemini lane holds every Antigravity account.
    const ag = await screen.findByRole("region", { name: "Antigravity (Gemini)" })
    const layout = within(ag).getByRole("radiogroup", { name: "Antigravity (Gemini) layout" })
    expect(within(layout).getByRole("radio", { name: "Wall" })).toBeChecked()
    // Every section starts collapsed, showing its title, count and soonest return.
    const ready = within(ag).getByRole("button", { name: /^Antigravity \(Gemini\) Ready, \d+ accounts/ })
    expect(ready).toHaveAttribute("aria-expanded", "false")
    expect(within(ag).getByRole("button", { name: /^Antigravity \(Gemini\) Needs sign-in or locked/ })).toHaveAttribute("aria-expanded", "false")
    const waiting = within(ag).getByRole("button", { name: /^Antigravity \(Gemini\) Waiting/ })
    expect(waiting).toHaveAttribute("aria-expanded", "false")
    expect(waiting).toHaveTextContent(/first back/)
    // The label replaces the visible text for screen readers, so it carries the return time too.
    expect(waiting.getAttribute("aria-label")).toMatch(/^Antigravity \(Gemini\) Waiting, \d+ accounts?, first back \S/)
    expect(waiting.getAttribute("aria-label")).toContain(waiting.querySelector(".wgroup-soon")!.textContent!)
    expect(within(ag).getByRole("button", { name: /^Antigravity \(Gemini\) Week spent/ })).toHaveAttribute("aria-expanded", "false")
    await user.click(ready)
    expect(ready).toHaveAttribute("aria-expanded", "true")
    await user.click(within(layout).getByRole("radio", { name: "List" }))
    // 16 Ultra accounts and one Workspace account.
    expect(ag.querySelectorAll(".arow2")).toHaveLength(17)
  })

  /** A provider's Wall group triggers, with the account count each one names. */
  const wallGroups = (block: HTMLElement) =>
    within(block)
      .queryAllByRole("heading", { level: 4 })
      .flatMap((h) => within(h).queryAllByRole("button"))
      .map((b) => ({ b, n: Number(/, (\d+) accounts?(?:, first back .+)?$/.exec(b.getAttribute("aria-label") ?? "")?.[1]) }))

  /** Wall by default, every group collapsed; a group opens to its rows; List and back switch cleanly. */
  async function checkWall(name: string, total: number) {
    const user = userEvent.setup()
    const block = await screen.findByRole("region", { name })
    const layout = within(block).getByRole("radiogroup", { name: `${name} layout` })
    expect(within(layout).getByRole("radio", { name: "Wall" })).toBeChecked()
    expect(within(layout).getByRole("radio", { name: "List" })).not.toBeChecked()
    expect(block.querySelector(".alist-ctl")).toContainElement(layout)
    expect(block.querySelector(".wall")).not.toBeNull()
    // Every group starts collapsed, with no rows on screen; the counts cover every account.
    const groups = wallGroups(block)
    expect(groups.length).toBeGreaterThan(0)
    for (const g of groups) expect(g.b).toHaveAttribute("aria-expanded", "false")
    expect(groups.reduce((t, g) => t + g.n, 0)).toBe(total)
    expect(block.querySelectorAll(".arow2")).toHaveLength(0)
    // Opening a group shows exactly its rows.
    const first = groups[0]!
    await user.click(first.b)
    expect(first.b).toHaveAttribute("aria-expanded", "true")
    expect(block.querySelectorAll(".arow2")).toHaveLength(first.n)
    // List: every account as a flat row, no groups.
    await user.click(within(layout).getByRole("radio", { name: "List" }))
    expect(within(layout).getByRole("radio", { name: "List" })).toBeChecked()
    expect(block.querySelector(".wall")).toBeNull()
    expect(wallGroups(block)).toHaveLength(0)
    expect(block.querySelectorAll(".arows .arow2")).toHaveLength(total)
    // Back to Wall: grouped again, every group collapsed.
    await user.click(within(layout).getByRole("radio", { name: "Wall" }))
    expect(block.querySelector(".wall")).not.toBeNull()
    expect(wallGroups(block)).toHaveLength(groups.length)
    for (const g of wallGroups(block)) expect(g.b).toHaveAttribute("aria-expanded", "false")
    expect(block.querySelectorAll(".arow2")).toHaveLength(0)
  }

  const demoCount = async (provider: string) => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    return ov.capacity!.accounts.filter((a) => a.provider === provider).length
  }

  test("small providers (12 accounts or fewer) open as a collapsed Wall with a Wall | List toggle", async () => {
    const claude = await demoCount("claude_code")
    const codex = await demoCount("codex")
    expect(claude).toBeGreaterThan(1)
    expect(claude).toBeLessThanOrEqual(12)
    expect(codex).toBeGreaterThan(1)
    expect(codex).toBeLessThanOrEqual(12)
    render(<Overview />)
    await checkWall("Claude Code", claude)
    await checkWall("Codex", codex)
  })

  test("a 1-account provider opens as a collapsed Wall with a Wall | List toggle", async () => {
    expect(await demoCount("muse")).toBe(1)
    render(<Overview />)
    await checkWall("Muse", 1)
    expect(wallGroups(screen.getByRole("region", { name: "Muse" }))).toHaveLength(1)
  })

  test("the Accounts page opens every provider as a collapsed Wall too", async () => {
    const claude = await demoCount("claude_code")
    render(<Accounts />)
    await checkWall("Claude Code", claude)
    await checkWall("Muse", 1)
  })

  test("wall sections follow the four states and all start collapsed", () => {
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
      ["ready", 1, false],
      ["waiting", 2, false],
      ["spent", 1, false],
      ["blocked", 2, false],
    ])
    expect(s[1]!.soonest).toBe(inH(1))
  })

  test("disabled accounts get their own collapsed Disabled group, never Needs sign-in or locked, with no return time", () => {
    const caps = [
      { account_id: "b", state: "needs_signin", unlock_at: null },
      // Disabled wins over rest, and an unlock time never makes it "first back".
      { account_id: "d", state: "disabled", unlock_at: inH(3), binding: "rest", routing_priority: "rest" },
      { account_id: "d2", state: "disabled", unlock_at: inH(1) },
      { account_id: "r", state: "ready", unlock_at: null },
    ] as AccountCapacity[]
    expect(wallSections(caps, NOW).map((x) => [x.key, x.title, x.accounts.map((a) => a.account_id), x.soonest, x.open])).toEqual([
      ["ready", "Ready", ["r"], null, false],
      ["blocked", "Needs sign-in or locked", ["b"], null, false],
      ["disabled", "Disabled", ["d", "d2"], null, false],
    ])
  })

  test("a disabled account is counted in the provider header and walled as Disabled", () => {
    const on = deriveAccountCapacity(acct("on", "On", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)]), NOW)
    const off = deriveAccountCapacity(acct("off", "Off", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)], { enabled: false }), NOW)
    expect(off.state).toBe("disabled")
    const p = deriveProviderCapacity("claude_code", [on, off])
    expect(p.counts).toMatchObject({ ready: 1, disabled: 1, needs_signin: 0, locked: 0 })
    render(<ProviderHead cap={p} accounts={[on, off]} />)
    expect(screen.getByText("1 ready · 1 disabled")).toBeInTheDocument()
    render(<AccountList provider="claude_code" caps={[on, off]} now={NOW} onOpen={() => {}} actionFor={() => null} />)
    const group = screen.getByRole("button", { name: "Claude Code Disabled, 1 account" })
    expect(group).toHaveAttribute("aria-expanded", "false")
    expect(screen.queryByRole("button", { name: /Needs sign-in or locked/ })).toBeNull()
  })

  test("the drawer shows every bucket, poll age, capacity source, grants and actions", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    await openWallGroups()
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
    // Wall groups start collapsed: open the one holding the account first.
    // The account sits in both Antigravity lanes: open its group in the first.
    await user.click((await screen.findAllByRole("button", { name: /^Antigravity \(Gemini\) Needs sign-in or locked/ }))[0]!)
    await user.click((await screen.findAllByRole("button", { name: "Antigravity Ultra #2 details" }))[0]!)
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

  test("the stale-row mute is scoped to the row modifier in the stylesheet", () => {
    const css = new TextDecoder().decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
    expect(css).toMatch(/\.arow2\.is-stale \.cap-s \{/)
    expect(css).not.toMatch(/(^|\n)\.stale \.cap-s/)
  })

  test("a never-polled account draws no ink and says it is not checked yet", () => {
    // The router reports a never-polled account as fully usable; nothing is known about it yet.
    const blank = deriveAccountCapacity(acct("n", "New", [], { last_checked_at: null }), NOW)
    const cap: AccountCapacity = { ...blank, quota_known: false, usable_now_pct: 100, short_left_pct: null, week_left_pct: null }
    expect(weekFill(cap)).toEqual({ solid: 0, hatched: 0 })
    expect(poolSegments([cap])[0]!.now).toEqual({ solid: 0, hatched: 0 })
    const { container } = render(<AccountRow cap={cap} now={NOW} onOpen={() => {}} />)
    expect(container.querySelectorAll(".cap-s")).toHaveLength(0)
    expect(container).toHaveTextContent("Not checked yet")
    expect(screen.getByRole("img", { name: "New week: not checked yet" })).toBeInTheDocument()
  })

  test("a group out only for its 5h window reads waiting, not spent", () => {
    const base = deriveAccountCapacity(acct("g", "G", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)]), NOW)
    const fam = (family: string, week: number, eligible: boolean) => ({
      family,
      short_left_pct: eligible ? 80 : 0,
      short_resets_at: inH(2),
      week_left_pct: week,
      week_resets_at: inH(90),
      usable_now_pct: eligible ? 80 : 0,
      trapped_week_pct: eligible ? 0 : week,
      eligible,
      ineligible_reason: eligible ? null : "EXHAUSTED:5h",
    })
    const waiting: AccountCapacity = { ...base, provider: "antigravity", families: [fam("gemini", 60, false), fam("claude_gpt", 70, true)], exhausted_scopes: ["gemini"] }
    expect(scopeDivergence(waiting)).toBe("Gemini waiting · Third-party models ready")
    const gone: AccountCapacity = { ...waiting, families: [fam("gemini", 0, false), fam("claude_gpt", 70, true)] }
    expect(scopeDivergence(gone)).toMatch(/^Gemini spent · /)
  })

  test("the drawer reads poll age and staleness from one timestamp", async () => {
    const a = acct("d", "Drawer acct", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)], { last_checked_at: inH(-0.03) })
    const cap: AccountCapacity = { ...deriveAccountCapacity(a, NOW), updated_at: inH(-0.5) }
    stubFetchWithDemo()
    render(<AccountDrawer account={a} cap={cap} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    const dd = screen.getByText("Last poll").nextElementSibling!
    expect(dd).toHaveTextContent(`${ago(cap.updated_at!, NOW)} · stale`)
    expect(dd).not.toHaveTextContent(ago(a.last_checked_at!, NOW))
    await act(async () => {})
  })

  test("the drawer's Use reset confirm says when a scoped reset gives back its weekly share", async () => {
    const user = userEvent.setup()
    const grant = (id: string, label: string, over: Partial<AccountGrant>): AccountGrant => ({
      id,
      label,
      scope: { type: "scoped", value: "fable" },
      clears: ["scoped_weekly"],
      restarts_week: false,
      requires_limit: false,
      expires_at: inH(48),
      usable_now: true,
      resets_left: 1,
      expiring_soon: false,
      effective_mode: "auto",
      ...over,
    })
    const a = acct("gb", "Give back", [bucket("five_hour", 10, 1), bucket("seven_day", 10, 50)], {
      grants: [
        grant("gb-share", "Fable share reset", { gives_back_weekly: true }),
        grant("gb-only", "Fable-only reset", { gives_back_weekly: false }),
        grant("gb-week", "Week restart", { scope: { type: "all_models" }, clears: ["five_hour", "seven_day"], restarts_week: true }),
      ],
    })
    render(<AccountDrawer account={a} cap={deriveAccountCapacity(a, NOW)} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    const copy = {
      "Fable share reset": "Clears Fable usage and restores its share of your 5-hour and weekly limits. The account keeps its reset date.",
      "Fable-only reset": "Clears the limit now. The account keeps its reset date.",
      "Week restart": "Clears the limit now and restarts this account's week; its upcoming natural refill is lost.",
    }
    for (const [label, description] of Object.entries(copy)) {
      await user.click(screen.getByRole("button", { name: `Use reset: ${label} on Give back` }))
      const dlg = await screen.findByRole("alertdialog")
      expect(dlg).toHaveTextContent(description)
      await user.keyboard("{Escape}")
      await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    }
    expect(calls.some((c) => c.url.includes("/spend"))).toBe(false)
  })

  test("givesBackWeekly trusts the router and infers only when it is silent", () => {
    const g = (over: Partial<AccountGrant>): AccountGrant => ({
      id: "g",
      label: "G",
      scope: { type: "scoped", value: "fable" },
      clears: ["scoped_weekly"],
      restarts_week: false,
      requires_limit: false,
      expires_at: null,
      usable_now: true,
      resets_left: 1,
      expiring_soon: false,
      effective_mode: "auto",
      ...over,
    })
    expect(givesBackWeekly(g({}))).toBe(true)
    expect(givesBackWeekly(g({ gives_back_weekly: false }))).toBe(false)
    expect(givesBackWeekly(g({ clears: ["scoped_weekly", "seven_day"] }))).toBe(false)
    expect(givesBackWeekly(g({ gives_back_weekly: true, restarts_week: true }))).toBe(false)
    expect(givesBackWeekly(g({ gives_back_weekly: true, scope: { type: "all_models" } }))).toBe(false)
    expect(resetEffect(g({ scope: { type: "all_models" }, gives_back_weekly: true }))).toBe("Clears the limit now. The account keeps its reset date.")
  })

  test("a pool under half a percent leads as 0%, never 0% beside a runway", () => {
    const a = deriveAccountCapacity(acct("t", "Thin", [bucket("five_hour", 99.7, 2), bucket("seven_day", 50, 90)]), NOW)
    const pool = deriveProviderCapacity("claude_code", [a])
    expect(pool.usable_now_pct).toBe(0.3)
    const runway: Runway = { provider: "claude_code", days_runway: 2.1, runs_dry_at: inH(50), days_runway_with_resets: 2.1, runs_dry_at_with_resets: inH(50), hours_gained: 0, api_usd_saved: 0, reason: "", has_demand: true, horizon_days: 14 }
    const lead = leadSentence({ generated_at: inH(0), providers: [pool], accounts: [a] }, [runway], NOW)!
    expect(lead.hit).toBe("0%")
    expect(lead.rest).toMatch(/^Claude usable/)
    expect(lead.rest).not.toMatch(/days/)
    expect(lead.provider.provider).toBe("claude_code")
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

  test("a hard-locked account gets its own Locked swimlane, a transient lock never does", async () => {
    // Mirrors the router: hard locks enter the hourly simulation, transient ones only the capacity snapshot
    // (transient_locks_reach_the_capacity_snapshot_but_never_the_hourly_simulation).
    const f = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=24&provider=antigravity")
    const lane = f.swimlanes.find((l) => l.account_id === "ag-ultra-13")!
    expect(lane.segments[0]!.state).toBe("locked")
    const lane12 = f.swimlanes.find((l) => l.account_id === "ag-ultra-12")!
    expect(lane12.segments.length).toBeGreaterThan(0)
    expect(lane12.segments.every((s) => s.state !== "locked")).toBe(true)
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    expect(ov.capacity!.accounts.find((a) => a.account_id === "ag-ultra-12")!.state).toBe("locked")
    expect(LANE_WORD.locked).toBe("Locked")
    const { container } = render(<Swimlanes lanes={[lane, lane12]} points={f.series.antigravity!} horizonHours={24} now={NOW} />)
    const segs = container.querySelectorAll<SVGRectElement>("rect.ln-locked")
    expect(segs).toHaveLength(1)
    expect(segs[0]!.getAttribute("class")).toBe("ln ln-locked")
    expect(segs[0]!.querySelector("title")!.textContent).toMatch(/^Antigravity Ultra #13: Locked /)
    const legend = container.querySelector(".legend")!
    expect(legend.querySelector("i.lnl.ln-locked")).not.toBeNull()
    expect([...legend.querySelectorAll("span")].map((e) => e.textContent)).toContain("Locked")
    expect(container.textContent).not.toMatch(/undefined/)
    for (const title of container.querySelectorAll("title")) expect(title.textContent).not.toMatch(/undefined/)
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
    // A group card is one provider's group: the provider filter follows it.
    await waitFor(() => expect(calls.some((c) => c.url === "/api/forecast?horizon_hours=168&provider=antigravity&group=gemini")).toBe(true))
    // Gemini is a whole Antigravity lane: the chart is named after the lane.
    await screen.findByRole("heading", { level: 2, name: /^Antigravity \(Gemini\), next 7d$/ })
    // The narrowed reply lists only Gemini, but the cards still offer the provider's other groups.
    const cards = await screen.findAllByRole("button", { name: /^Chart .+ on Antigravity$/ })
    expect(cards.length).toBeGreaterThan(1)
    expect(screen.getByRole("button", { name: "Chart Gemini on Antigravity" })).toHaveAttribute("aria-pressed", "true")
  })

  test("model-group choices come from an unfiltered catalog and reset when the provider drops them", () => {
    const g = (provider: ModelGroupCapacity["provider"], group: string): ModelGroupCapacity => ({ provider, group, accounts: 1, ready_accounts: 1, exhausted_accounts: 0, usable_now_pct: 50, week_left_pct: 60, next_reset_at: null })
    const all = [g("claude_code", "opus"), g("claude_code", "fable"), g("antigravity", "gemini"), g("antigravity", "claude_gpt")]
    let cat = mergeCatalog([], { provider: null, group: null, model_groups: all })
    expect(groupsFor(cat, "all")).toEqual(["opus", "fable", "gemini", "claude_gpt"])
    expect(groupsFor(cat, "antigravity")).toEqual(["gemini", "claude_gpt"])
    // A reply narrowed to one group says nothing about the others.
    cat = mergeCatalog(cat, { provider: "antigravity", group: "gemini", model_groups: [all[2]!] })
    expect(groupsFor(cat, "antigravity")).toEqual(["gemini", "claude_gpt"])
    // A provider's unfiltered reply replaces only that provider's groups.
    cat = mergeCatalog(cat, { provider: "claude_code", group: null, model_groups: [all[0]!] })
    expect(groupsFor(cat, "claude_code")).toEqual(["opus"])
    expect(groupsFor(cat, "antigravity")).toEqual(["gemini", "claude_gpt"])
    // Gemini, then Provider -> Claude Code: Claude reports no Gemini group, so the filter resets.
    expect(groupAfterProvider(cat, "claude_code", "gemini")).toBe("all")
    expect(groupAfterProvider(cat, "all", "gemini")).toBe("gemini")
    expect(groupAfterProvider(cat, "antigravity", "gemini")).toBe("gemini")
  })

  test("a group no account of the charted provider reports shows an empty state, not a 0% line", async () => {
    const user = userEvent.setup()
    const base = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168&provider=claude_code&group=gemini")
    // The router still charts the named provider: a flat 0% line with nothing behind it.
    expect(base.series.claude_code!.every((p) => p.usable_pct_with === 0)).toBe(true)
    expect(base.model_groups).toEqual([])
    calls = stubFetchWithDemo({ "GET /api/forecast": base })
    render(<Forecast />)
    expect(await screen.findByText("No Claude Code account has a Gemini limit.")).toBeInTheDocument()
    expect(screen.queryByRole("slider")).toBeNull()
    expect(screen.getByRole("heading", { level: 2, name: /^Claude Gemini, next 7d$/ })).toBeInTheDocument()
    await user.click(screen.getByRole("button", { name: "All models" }))
    await act(async () => {})
  })

  test("the demo narrows a group's chart to the accounts that report it", async () => {
    const all = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=24")
    const gemini = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=24&group=gemini")
    expect(Object.keys(gemini.series)).toEqual(["antigravity"])
    expect(Object.keys(all.series).length).toBeGreaterThan(1)
    expect(gemini.model_groups.every((g) => g.group === "gemini")).toBe(true)
  })

  test("the chart heading follows the reply on screen, not the selection", async () => {
    const reply = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=48&provider=codex")
    calls = stubFetchWithDemo({ "GET /api/forecast": reply })
    render(<Forecast />)
    // The selection is still 7d / all providers; the chart shows a 48h Codex reply.
    expect(await screen.findByRole("heading", { level: 2, name: /^Codex, next 48h$/ })).toBeInTheDocument()
    await act(async () => {})
  })

  test("the first arrow key from rest lands on the current hour", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    const slider = await screen.findByRole("slider")
    slider.focus()
    await user.keyboard("{ArrowRight}")
    expect(slider.getAttribute("aria-valuetext")).not.toBeNull()
    expect(slider).toHaveAttribute("aria-valuenow", "0")
    await user.keyboard("{ArrowRight}")
    expect(slider).toHaveAttribute("aria-valuenow", "1")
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

describe("Usage: recent errors", () => {
  test("a session limit is its own local kind in plain words", async () => {
    render(<Usage />)
    const row = (await screen.findByText("Every account is at its session limit")).closest(".err-row")
    expect(row).not.toBeNull()
    expect(row).toHaveTextContent("Local")
    expect(row).toHaveTextContent("gemini-4-neon · Session limit")
    expect(row).toHaveTextContent("503")
    expect(row).not.toHaveTextContent("session_limit")
    expect(row).not.toHaveTextContent("quota")
  })
})

describe("Overview alerts", () => {
  test("the full alert list is one click away", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    const more = await screen.findByRole("button", { name: "Show 3 more alerts" })
    expect(more).toHaveAttribute("aria-expanded", "false")
    const attn = () => document.querySelectorAll(".attn[role=alert]").length
    expect(attn()).toBe(3)
    await user.click(more)
    await waitFor(() => expect(attn()).toBe(6))
    const fewer = screen.getByRole("button", { name: "Show fewer alerts" })
    expect(fewer).toHaveAttribute("aria-expanded", "true")
    await user.click(fewer)
    await waitFor(() => expect(attn()).toBe(3))
  })

  test("the toggle works from the keyboard and stays on screen when the list expands", async () => {
    const user = userEvent.setup()
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView")
    try {
      render(<Overview />)
      const toggle = await screen.findByRole("button", { name: "Show 3 more alerts" })
      const attn = () => document.querySelectorAll(".attn[role=alert]").length
      toggle.focus()
      await user.keyboard("{Enter}")
      await waitFor(() => expect(attn()).toBe(6))
      expect(toggle).toHaveAttribute("aria-expanded", "true")
      expect(toggle).toHaveAccessibleName("Show fewer alerts")
      expect(toggle).toHaveFocus()
      expect(scroll).toHaveBeenCalledTimes(1)
      expect(scroll.mock.contexts[0]).toBe(toggle)
      expect(scroll).toHaveBeenCalledWith({ block: "nearest" })
      // Collapsing only removes alerts below the top three: nothing to scroll.
      await user.keyboard(" ")
      await waitFor(() => expect(attn()).toBe(3))
      expect(toggle).toHaveAttribute("aria-expanded", "false")
      expect(toggle).toHaveFocus()
      expect(scroll).toHaveBeenCalledTimes(1)
    } finally {
      scroll.mockRestore()
    }
  })

  test("with three alerts or fewer there is no toggle", async () => {
    const demo = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const signin = demo.summary.attention.filter((a) => a.kind === "needs_signin").slice(0, 1)
    expect(signin).toHaveLength(1)
    const few: OverviewResponse = {
      ...demo,
      summary: { ...demo.summary, attention: signin, account_health: demo.summary.account_health ? { ...demo.summary.account_health, attention: 0, drained_domains: [] } : demo.summary.account_health },
    }
    const alerts = overviewAlerts(few, few.capacity!, [])
    expect(alerts.shown.length).toBeGreaterThan(0)
    expect(alerts.shown.length).toBeLessThanOrEqual(3)
    expect(alerts.more).toBe(0)
    calls = stubFetchWithDemo({ "GET /api/overview": few, "GET /api/providers": { providers: [] } })
    render(<Overview />)
    expect(await screen.findByText(alerts.shown[0]!.text)).toBeInTheDocument()
    await waitFor(() => expect(calls.some((c) => c.url.startsWith("/api/providers"))).toBe(true))
    const shown = document.querySelectorAll(".attn[role=alert]").length
    expect(shown).toBeGreaterThan(0)
    expect(shown).toBeLessThanOrEqual(3)
    expect(screen.queryByRole("button", { name: /more alerts?$|^Show fewer alerts$/ })).toBeNull()
    expect(document.querySelector(".attn-more")).toBeNull()
  })

  test("at most three, sign-ins grouped, with the reset advice and no Next up section", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const alerts = overviewAlerts(ov, ov.capacity!, [])
    expect(alerts.shown.map((a) => a.text)).toEqual(["3 accounts need sign-in", "Antigravity Ultra #2 needs verification", "Whole domain out"])
    // The never-served seat, the logins that end soon and the locked accounts wait behind the more urgent three.
    expect(alerts.more).toBe(3)
    render(<Overview />)
    const advice = await screen.findByRole("region", { name: "Reset advice" })
    expect(advice).toHaveTextContent("Use Week restart on OpenAI Pro #1 now")
    // The Next up section is gone; the account rows keep their quiet Next badge.
    expect(screen.queryByRole("region", { name: "Next up" })).toBeNull()
    expect(screen.queryByRole("heading", { name: "Next up" })).toBeNull()
    await openWallGroups()
    await waitFor(() => expect(document.querySelector(".a-next")).not.toBeNull())
    expect(screen.getByText("Paid API, 24h").nextElementSibling).toHaveTextContent("$25.35")
  })
})

describe("a reset due now with no runway gain still reads as due", () => {
  // A week restart under demand the account cannot carry for a week: it keeps work going now, but the
  // horizon holds as many refills either way, so it gains no runway and (without a paid fallback) saves no API.
  const rec = (over: Partial<Recommendation>): Recommendation => ({
    grant_id: "g",
    account_id: "a",
    provider: "codex",
    label: "Full reset",
    action: { type: "spend_now" },
    effective_mode: "auto",
    scheduled_at: null,
    expires_at: null,
    hours_gained: 0,
    api_usd_saved: 0,
    forfeited_refill_usd: 61,
    net_value_usd: -0.7,
    trigger: "shortfall_rescue",
    reason: "Codex account `a` runs out of weekly capacity; redeeming now recovers about $120.",
    ...over,
  })
  const LATER = "2026-12-20T00:00:00Z"
  const wait = rec({ grant_id: "w", action: { type: "wait" }, trigger: "none" })
  const planned = rec({ grant_id: "p", action: { type: "schedule_at", at: LATER }, scheduled_at: LATER, hours_gained: 8 })
  const zeroPlanned = rec({ grant_id: "z", action: { type: "schedule_at", at: LATER }, scheduled_at: LATER })
  const held = rec({ grant_id: "h", effective_mode: "hold" })
  const holdAction = rec({ grant_id: "ha", action: { type: "hold" } })

  test("focus keeps a zero-gain reset due now, never a held one or a zero-gain plan", () => {
    expect(focusRecommendation([wait, rec({})])?.grant_id).toBe("g")
    expect(focusRecommendation([planned, rec({})])?.grant_id).toBe("g")
    expect(focusRecommendation([held, holdAction, wait])).toBeNull()
    expect(focusRecommendation([zeroPlanned])).toBeNull()
    expect(focusRecommendation([zeroPlanned, planned])?.grant_id).toBe("p")
  })

  test("the outlook is due, planned or none from active resets only", () => {
    expect(resetOutlook([wait, rec({})])).toBe("due")
    expect(resetOutlook([wait, rec({ action: { type: "harvest" }, trigger: "expiry_harvest" })])).toBe("due")
    expect(resetOutlook([wait, zeroPlanned])).toBe("planned")
    expect(resetOutlook([planned, rec({})])).toBe("due")
    expect(resetOutlook([wait, held, holdAction])).toBe("none")
    expect(resetOutlook([])).toBe("none")
  })

  /** The demo's resets reply with Codex leading the runway, no runway gain, and only `recs` planned. */
  async function resetsWith(recs: Recommendation[]): Promise<ResetsResponse> {
    const base = await demoFetch<ResetsResponse>("GET", "/api/resets")
    const runway = base.plan.runway
      .filter((r) => r.provider === "codex")
      .map((r) => ({ ...r, hours_gained: 0, api_usd_saved: 0, days_runway_with_resets: r.days_runway, runs_dry_at_with_resets: r.runs_dry_at }))
    expect(runway).toHaveLength(1)
    return { ...base, plan: { ...base.plan, runway, recommendations: recs } }
  }

  test("Overview advises the zero-gain reset due now", async () => {
    calls = stubFetchWithDemo({ "GET /api/resets": await resetsWith([wait, rec({})]) })
    render(<Overview />)
    const advice = await screen.findByRole("region", { name: "Reset advice" })
    expect(advice).toHaveTextContent(/Use Full reset on .+ now/)
    expect(advice).toHaveTextContent("runs out of weekly capacity")
  })

  test.each([
    ["a zero-gain reset due now", [wait, rec({})], "Reset due now"],
    ["a harvest due now", [rec({ action: { type: "harvest" }, trigger: "expiry_harvest" })], "Reset due now"],
    ["a reset planned for later", [wait, zeroPlanned], "Reset planned"],
    ["only waiting or held resets", [wait, held, holdAction], "No reset needed"],
  ])("Forecast says so with %s", async (_, recs, want) => {
    calls = stubFetchWithDemo({ "GET /api/resets": await resetsWith(recs as Recommendation[]) })
    render(<Forecast />)
    await waitFor(() => expect(document.querySelector(".answer .also")).toHaveTextContent(want))
    expect(document.querySelector(".answer .also")).toHaveTextContent(new RegExp(`^${want}$`))
    await act(async () => {})
  })

  test("Forecast never shows another provider's reset under the lead's runway", async () => {
    const other = { provider: "claude_code" as const, account_id: "cc" }
    const recs = [
      wait,
      rec({ ...other, grant_id: "cc-planned", action: { type: "schedule_at", at: LATER }, scheduled_at: LATER, hours_gained: 8 }),
      rec({ ...other, grant_id: "cc-harvest", action: { type: "harvest" }, trigger: "expiry_harvest" }),
    ]
    calls = stubFetchWithDemo({ "GET /api/resets": await resetsWith(recs) })
    render(<Forecast />)
    await waitFor(() => expect(document.querySelector(".answer .also")).toHaveTextContent(/^No reset needed$/))
    expect(document.querySelector(".answer .also")).not.toHaveTextContent(/Reset planned|Reset due now/)
    await act(async () => {})
  })
})
