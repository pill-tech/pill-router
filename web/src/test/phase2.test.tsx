import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { readFileSync } from "node:fs"
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type {
  Account,
  AccountCapacity,
  ActivityEventsPage,
  DetailedForecast,
  OverviewResponse,
  PoolCapacitySnapshot,
  ProviderCapacity,
  QuotaBucket,
  ResetPolicy,
  ResetPreview,
  ResetsResponse,
  RoutePreview,
  StateCounts,
} from "../api/types"
import { AccountDrawer, PRIORITY_NOTE, bucketFill, priorityToast } from "../components/AccountDrawer"
import { ActivityLog, eventTone, eventsPath, plainSummary } from "../components/ActivityLog"
import { AccountRow, ProviderHead } from "../components/Capacity"
import { hourReadout } from "../components/ForecastChart"
import {
  capacityFor,
  deriveAccountCapacity,
  isResting,
  poolSegments,
  priorityTag,
  scopeDivergence,
  shortFill,
  stateCounts,
  stripUnlock,
  wallSections,
  weekFill,
} from "../lib/capacity"
import { skipReason } from "../lib/format"
import { invalidate } from "../lib/resource"
import { Forecast, coveredDelta, coveredHeadline, firstShort, forecastPath, paidDelta, previewHeadline, span, whatIfActive } from "../views/Forecast"
import { Overview } from "../views/Overview"
import { openGroups, openWallGroups, showList, stubFetchWithDemo, undoAtEnd, type Call } from "./fetch-demo"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))

const HERE = import.meta.url
const read = (rel: string): string => new TextDecoder().decode(readFileSync(decodeURIComponent(new URL(rel, HERE).pathname)))
/** CSS without its comments, so prose in a comment never reads as a rule. */
const uncomment = (css: string) => css.replace(/\/\*[\s\S]*?\*\//g, "")
const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const JARGON = /\b(ACP|SSE|SQLite|TOML|PKCE|mutex)\b/
const text = () => document.body.textContent ?? ""

let calls: Call[]
beforeEach(() => {
  calls = stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
  vi.clearAllMocks()
})
afterEach(() => vi.unstubAllGlobals())

// ------------------------------------------------------------------ literal router fixtures (serde shapes on main)

/** An `AccountCapacity` exactly as `crates/planner/src/capacity.rs` serializes a resting account. */
const RESTING_CAP: AccountCapacity = JSON.parse(`{
  "account_id": "cc-rest",
  "label": "Rest acct",
  "provider": "claude_code",
  "plan_tier": "max_20x",
  "enabled": true,
  "tier_weight": 20.0,
  "calibrated": true,
  "calibration_source": "measured",
  "quota_known": true,
  "state": "ready",
  "low": false,
  "binding": "rest",
  "short_left_pct": 90.0,
  "short_resets_at": "${inH(2)}",
  "week_left_pct": 60.0,
  "week_resets_at": "${inH(90)}",
  "usable_now_pct": 0.0,
  "trapped_week_pct": 60.0,
  "unlock_at": null,
  "unlock_adds_pct": 0.0,
  "route_rank": null,
  "routing_priority": "rest",
  "scoped_caps": [],
  "families": [],
  "exhausted_scopes": [],
  "updated_at": "${inH(-0.05)}"
}`)

/** `StateCounts` with the additive `resting` count. */
const COUNTS: StateCounts = JSON.parse(
  `{"total":3,"enabled":3,"ready":1,"low":0,"waiting_5h":1,"week_spent":0,"group_spent":0,"locked":0,"needs_signin":0,"disabled":0,"resting":1}`,
)

/** `GET /api/events` as `crates/server/src/admin.rs` returns it (`detail` present, never shown). */
const EVENTS_PAGE: ActivityEventsPage = JSON.parse(`{
  "events": [
    {"id": 42, "ts": "${inH(-0.1)}", "kind": "reset_redeemed", "severity": "error", "provider": "codex", "account_id": "codex-pro-1", "summary": "A banked reset on OpenAI Pro #1 was turned down by the provider", "detail": {"status": "rejected", "raw": "{\\"error\\":\\"REJECTED_BY_UPSTREAM\\"}"}},
    {"id": 41, "ts": "${inH(-1)}", "kind": "account_control", "severity": "info", "provider": "claude_code", "account_id": "cc-max-1", "summary": "Claude Max #1 set to Use first", "detail": {"change": "routing_priority", "from": "normal", "to": "use_first"}},
    {"id": 40, "ts": "${inH(-2)}", "kind": "quota_lock", "severity": "warn", "provider": "codex", "account_id": "codex-pro-2", "model": "gpt-6-astra", "summary": "OpenAI Pro #2 reached its limit for gpt-6-astra; paused for now"},
    {"id": 39, "ts": "${inH(-3)}", "kind": "signin_alert", "severity": "warn", "provider": "claude_code", "account_id": "cc-max-4", "summary": "Claude Max #4 needs to be signed in again"},
    {"id": 38, "ts": "${inH(-4)}", "kind": "paid_api_spill", "severity": "warn", "provider": "openai-api", "model": "gpt-6-astra", "target": "api:openai-api", "summary": "No subscription account could serve gpt-6-astra, so paid API OpenAI API took over"},
    {"id": 37, "ts": "${inH(-5)}", "kind": "account_switch", "severity": "info", "provider": "claude_code", "account_id": "cc-max-2", "model": "claude-opus-5-5", "summary": "Switched claude-opus-5-5 from Claude Max #1 to Claude Max #2"}
  ],
  "has_more": false,
  "next_before_id": null
}`)

/** `ResetPreview` from `POST /api/resets/{id}/spend?dry_run=1`. */
const PREVIEW: ResetPreview = JSON.parse(`{
  "dry_run": true,
  "grant_id": "g-cc1-weekly",
  "account_id": "cc-max-1",
  "provider": "claude_code",
  "label": "Weekly reset",
  "redeemable_now": true,
  "on_hold": false,
  "runway_before_hours": 91.0,
  "runway_after_hours": 110.0,
  "hours_gained": 19.0,
  "paid_api_before_usd": 240.5,
  "paid_api_after_usd": 30.25,
  "paid_api_delta_usd": -210.25,
  "recovered_usd": 432.0,
  "weekly_giveback_usd": 0.0,
  "forfeited_refill_usd": 0.0,
  "summary": "Using it now: +19h runway · −$210 paid API"
}`)

/** The router's hold note, appended to "Using it now: …" with no closing stop. */
const HOLD_NOTE = ". It is on hold, so it will not be used until its policy changes"

// ------------------------------------------------------------------ routing priority and resting

describe("routing priority and resting", () => {
  test("resting is read from the priority or the rest binding, never from state, and a gate wins", () => {
    expect(isResting(RESTING_CAP)).toBe(true)
    // The binding alone says it (a snapshot from before the priority was echoed).
    expect(isResting({ ...RESTING_CAP, routing_priority: undefined })).toBe(true)
    // The priority alone says it too.
    expect(isResting({ ...RESTING_CAP, binding: "five_hour", state: "waiting_5h" })).toBe(true)
    for (const state of ["disabled", "needs_signin", "locked"] as const) expect(isResting({ ...RESTING_CAP, state })).toBe(false)
    expect(isResting({ ...RESTING_CAP, routing_priority: "normal", binding: "seven_day" })).toBe(false)
    expect(skipReason("RESTING")).toBe("Resting")
  })

  test("a resting row reads ⊘ Resting in the muted ink, with zero solid ink and hollow weekly room", () => {
    // Even a router that still reports something usable draws no solid ink for a resting account.
    const cap = { ...RESTING_CAP, usable_now_pct: 30 }
    expect(shortFill(cap)).toEqual({ solid: 0, hatched: 90 })
    expect(weekFill(cap)).toEqual({ solid: 0, hatched: 60 })
    expect(poolSegments([cap])[0]).toMatchObject({ now: { solid: 0 }, week: { solid: 0, hatched: 60 } })
    const { container } = render(<AccountRow cap={cap} now={NOW} isNext onOpen={() => {}} />)
    expect(container.querySelectorAll(".cap-s")).toHaveLength(0)
    expect(container.querySelectorAll(".cap-h").length).toBeGreaterThan(0)
    const st = container.querySelector(".st")!
    expect(st).toHaveClass("st-rest")
    expect(st).not.toHaveClass("st-crit")
    expect(st).toHaveTextContent("⊘Resting")
    // Never the next account to serve.
    expect(container).not.toHaveTextContent("Next")
    const css = read("../styles/app.css")
    expect(css).toMatch(/\.st-spent,\s*\.st-blocked,\s*\.st-rest \{\s*color: var\(--mu\);/)
    expect(css).not.toMatch(/\.st-rest[^{]*\{[^}]*--sig/)
  })

  test("the drawer draws every window of a resting account hollow", () => {
    const b: QuotaBucket = { key: "seven_day", used_pct: 40, resets_at: inH(90) }
    expect(bucketFill(b, RESTING_CAP, NOW)).toEqual({ solid: 0, hatched: 60 })
  })

  test("non-normal priorities carry a quiet tag; normal, rest and older routers carry none", () => {
    const base = { ...RESTING_CAP, routing_priority: "normal" as const, binding: "five_hour", usable_now_pct: 50 }
    expect(priorityTag({ routing_priority: "use_first" })).toBe("Use first")
    expect(priorityTag({ routing_priority: "save_for_last" })).toBe("Save for last")
    expect(priorityTag({ routing_priority: "rest" })).toBeNull()
    expect(priorityTag({ routing_priority: "normal" })).toBeNull()
    expect(priorityTag({})).toBeNull()
    const { container } = render(<AccountRow cap={{ ...base, routing_priority: "use_first" }} now={NOW} onOpen={() => {}} />)
    const tag = within(container as HTMLElement).getByText("Use first")
    expect(tag).toHaveClass("tag", "tag-mu")
    expect(tag).not.toHaveClass("tag-crit")
  })

  test("the provider summary counts resting accounts", () => {
    const p = { provider: "claude_code", total_weight: 3, usable_now_pct: 30, week_left_pct: 50, trapped_week_pct: 20, counts: COUNTS, next_unlock: null } as ProviderCapacity
    render(<ProviderHead cap={p} accounts={[]} />)
    expect(screen.getByText("1 ready · 1 waiting · 1 resting")).toBeInTheDocument()
  })

  test("with an active group the provider head and its pool strips read that group", () => {
    const fam = (family: string, short: number, week: number) => ({
      family,
      short_left_pct: short,
      short_resets_at: inH(2),
      week_left_pct: week,
      week_resets_at: inH(90),
      usable_now_pct: Math.min(short, week),
      trapped_week_pct: Math.max(0, week - Math.min(short, week)),
      eligible: short > 0,
      ineligible_reason: short > 0 ? null : "EXHAUSTED:5h",
    })
    // Idle, full claude_gpt beside a gemini whose 5h window is full: the account reads half usable.
    const ag: AccountCapacity = {
      account_id: "ag",
      label: "Ultra",
      provider: "antigravity",
      plan_tier: "ultra",
      enabled: true,
      tier_weight: 10,
      calibrated: false,
      calibration_source: "nominal",
      quota_known: true,
      state: "ready",
      low: false,
      binding: "family_five_hour:gemini",
      short_left_pct: 50,
      short_resets_at: inH(2),
      week_left_pct: 80,
      week_resets_at: inH(90),
      usable_now_pct: 50,
      trapped_week_pct: 30,
      unlock_at: null,
      unlock_adds_pct: 0,
      route_rank: null,
      scoped_caps: [],
      families: [fam("claude_gpt", 100, 100), fam("gemini", 0, 60)],
      exhausted_scopes: ["gemini"],
      updated_at: inH(-0.05),
    }
    const locked: AccountCapacity = { ...ag, account_id: "lk", label: "Locked", state: "locked", usable_now_pct: 0, trapped_week_pct: 80, families: [fam("claude_gpt", 100, 100), fam("gemini", 100, 70)] }
    // Equal weights: the account's own average; for gemini nothing is usable now and the week shows 60% trapped.
    expect(poolSegments([ag])[0]!.now.solid).toBe(50)
    const [g, l] = poolSegments([ag, locked], "gemini")
    expect(g!.now.solid).toBe(0)
    expect(g!.week).toEqual({ solid: 0, hatched: 60 })
    // A locked account keeps nothing usable even where its gemini window is open.
    expect(l!.now.solid).toBe(0)
    expect(l!.week.solid).toBe(0)
    const counts: StateCounts = { ...COUNTS, total: 2, enabled: 2, ready: 0, waiting_5h: 1, locked: 1, resting: 0 }
    const p = { provider: "antigravity", total_weight: 20, usable_now_pct: 0, week_left_pct: 65, trapped_week_pct: 65, counts, next_unlock: null, active_group: "gemini" } as ProviderCapacity
    const { container } = render(<ProviderHead cap={p} accounts={[ag, locked]} />)
    expect(screen.getByRole("heading", { level: 3, name: "Antigravity (Gemini)" })).toBeInTheDocument()
    expect(screen.getByText("0 ready · 1 waiting · 1 blocked")).toBeInTheDocument()
    expect(screen.getByRole("group", { name: "Antigravity (Gemini) pool by account" })).toBeInTheDocument()
    expect(container.querySelectorAll(".strip-now .cap-s")).toHaveLength(0)
    expect(container.querySelectorAll(".strip-week .cap-s")).toHaveLength(0)
    cleanup()
    // Without one, the same accounts draw their own average.
    const plain = render(<ProviderHead cap={{ ...p, active_group: undefined }} accounts={[ag, locked]} />)
    expect(screen.getByRole("heading", { level: 3, name: "Antigravity" })).toBeInTheDocument()
    expect(plain.container.querySelectorAll(".strip-now .cap-s")).toHaveLength(1)
  })

  test("the client fallback mirrors rest: nothing usable, the week trapped, counted as resting", () => {
    const buckets: QuotaBucket[] = [
      { key: "five_hour", used_pct: 10, resets_at: inH(2) },
      { key: "seven_day", used_pct: 40, resets_at: inH(90) },
    ]
    const a = {
      id: "r",
      provider: "claude_code",
      label: "R",
      plan_tier: "pro",
      enabled: true,
      routing_priority: "rest",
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
    } as Account
    const c = deriveAccountCapacity(a, NOW, 0)
    expect(c).toMatchObject({ state: "ready", usable_now_pct: 0, trapped_week_pct: 60, binding: "rest", low: false, route_rank: null, routing_priority: "rest", unlock_at: null })
    const counts = stateCounts([c, deriveAccountCapacity({ ...a, id: "n", routing_priority: "normal" }, NOW)])
    expect(counts).toMatchObject({ total: 2, ready: 1, resting: 1 })
    // A gate wins over the priority.
    const off = deriveAccountCapacity({ ...a, enabled: false }, NOW)
    expect(off.state).toBe("disabled")
    expect(isResting(off)).toBe(false)
    expect(stateCounts([off])).toMatchObject({ disabled: 1, resting: 0 })
    // A priority change that lands before the next snapshot wins over the snapshot's row.
    const snap: PoolCapacitySnapshot = { generated_at: inH(0), providers: [], accounts: [{ ...c, routing_priority: "normal", binding: "seven_day", usable_now_pct: 60 }] }
    expect(capacityFor([a], snap, NOW).get("r")!.usable_now_pct).toBe(0)
  })

  test("Wall mode keeps resting accounts out of Ready, in a collapsed group of their own", () => {
    const caps = [
      { account_id: "r", state: "ready", unlock_at: null, binding: "five_hour" },
      { account_id: "z", state: "ready", unlock_at: null, binding: "rest", routing_priority: "rest" },
      { account_id: "z2", state: "waiting_5h", unlock_at: null, binding: "rest", routing_priority: "rest" },
      { account_id: "b", state: "needs_signin", unlock_at: null, binding: null, routing_priority: "rest" },
    ] as AccountCapacity[]
    expect(wallSections(caps, NOW).map((x) => [x.key, x.title, x.accounts.map((a) => a.account_id), x.open])).toEqual([
      ["ready", "Ready", ["r"], false],
      ["resting", "Resting", ["z", "z2"], false],
      ["blocked", "Needs sign-in or locked", ["b"], false],
    ])
  })

  test("the demo serves every priority, with trapped room on the resting account", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const cap = (id: string) => ov.capacity!.accounts.find((a) => a.account_id === id)!
    expect(cap("cc-max-2").routing_priority).toBe("use_first")
    expect(cap("cc-max-3").routing_priority).toBe("save_for_last")
    expect(cap("ag-ultra-6")).toMatchObject({ routing_priority: "rest", binding: "rest", usable_now_pct: 0, route_rank: null })
    expect(cap("ag-ultra-6").trapped_week_pct).toBeGreaterThan(0)
    expect(ov.capacity!.providers.find((p) => p.provider === "antigravity")!.counts.resting).toBe(1)
    // Use first serves before the rest of its tier; Rest is skipped in plain words.
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=gemini-4-neon")
    expect(pv.skipped.find((s) => s.id === "ag-ultra-6")).toMatchObject({ reason: "RESTING", plain_reason: "Resting" })
    expect([pv.next, ...pv.alternates].some((t) => t?.kind === "subscription" && t.account_id === "ag-ultra-6")).toBe(false)
    expect(cap("cc-max-2").route_rank).toBe(0)
  })

  // Later tests see the seed, also when one of these stops halfway.
  const restorePriority = () => undoAtEnd(() => demoFetch("PATCH", "/api/accounts/cc-max-1", { routing_priority: "normal" }))

  test("the drawer sets the priority, says how it applies, and the row follows", async () => {
    restorePriority()
    const user = userEvent.setup()
    render(<Overview />)
    // The row changes state in place: on the flat List it stays on screen when it moves to Resting.
    await showList("Claude Code")
    await user.click(await screen.findByRole("button", { name: "Claude Max #1 details" }))
    const drawer = await screen.findByRole("dialog", { name: "Claude Max #1" })
    const group = within(drawer).getByRole("group", { name: "Routing priority for Claude Max #1" })
    expect(group).toHaveClass("chips")
    expect(within(group).getAllByRole("button").map((r) => r.textContent)).toEqual(["Use first", "Normal", "Save for last", "Rest"])
    expect(within(group).getByRole("button", { name: "Normal" })).toHaveAttribute("aria-pressed", "true")
    expect(within(drawer).getByText(PRIORITY_NOTE)).toBeInTheDocument()
    expect(PRIORITY_NOTE).toMatch(/new sessions/)
    expect(PRIORITY_NOTE).toMatch(/Running sessions stay on their account until they end or fail over/)
    await user.click(within(group).getByRole("button", { name: "Rest" }))
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH" && c.url === "/api/accounts/cc-max-1")).toBe(true))
    const patch = calls.find((c) => c.method === "PATCH" && c.url === "/api/accounts/cc-max-1")!
    expect(patch.body).toEqual({ routing_priority: "rest" })
    expect(patch.headers["X-Pill-Router-CSRF"]).toBe("1")
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Claude Max #1 is resting", undefined))
    await waitFor(() => expect(within(group).getByRole("button", { name: "Rest" })).toHaveAttribute("aria-pressed", "true"))
    const row = document.querySelector('.arow2[data-account="cc-max-1"]')!
    await waitFor(() => expect(row).toHaveTextContent("Resting"))
    expect(row.querySelectorAll(".cap-s")).toHaveLength(0)
    // The change lands in the activity log.
    const ev = await demoFetch<ActivityEventsPage>("GET", "/api/events?limit=1&kind=account_control")
    expect(ev.events[0]).toMatchObject({ account_id: "cc-max-1", summary: "Claude Max #1 is resting and takes no requests" })
    await user.click(within(group).getByRole("button", { name: "Normal" }))
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Claude Max #1 is back to normal", undefined))
    expect(priorityToast("X", "use_first")).toBe("X is used first")
    expect(priorityToast("X", "save_for_last")).toBe("X is saved for last")
  })

  test("arrow keys never change the priority: nothing is sent until a click, Space or Enter", async () => {
    restorePriority()
    const user = userEvent.setup()
    render(<Overview />)
    await openWallGroups()
    await user.click(await screen.findByRole("button", { name: "Claude Max #1 details" }))
    const drawer = await screen.findByRole("dialog", { name: "Claude Max #1" })
    const group = within(drawer).getByRole("group", { name: "Routing priority for Claude Max #1" })
    const normal = within(group).getByRole("button", { name: "Normal" })
    normal.focus()
    await user.keyboard("{ArrowRight}{ArrowRight}{ArrowLeft}{ArrowDown}{ArrowUp}{Home}{End}")
    const patches = () => calls.filter((c) => c.method === "PATCH")
    expect(patches()).toHaveLength(0)
    expect(normal).toHaveAttribute("aria-pressed", "true")
    expect(within(group).getByRole("button", { name: "Rest" })).toHaveAttribute("aria-pressed", "false")
    // Enter on a focused pill commits it; pressing the pill already on sends nothing.
    within(group).getByRole("button", { name: "Save for last" }).focus()
    await user.keyboard("{Enter}")
    await waitFor(() => expect(patches()).toHaveLength(1))
    expect(patches()[0]!.body).toEqual({ routing_priority: "save_for_last" })
    await waitFor(() => expect(within(group).getByRole("button", { name: "Save for last" })).toHaveAttribute("aria-pressed", "true"))
    await user.click(within(group).getByRole("button", { name: "Save for last" }))
    expect(patches()).toHaveLength(1)
    await user.click(within(group).getByRole("button", { name: "Normal" }))
    await waitFor(() => expect(patches()).toHaveLength(2))
    await waitFor(() => expect(normal).toHaveAttribute("aria-pressed", "true"))
  })

  test("a router without priorities shows no priority control", async () => {
    const a = { id: "o", provider: "codex", label: "Old", plan_tier: "pro", enabled: true, http_oauth_enabled: false, http_oauth_supported: true, status: "active", needs_signin: false, validation_required: false, expiring_soon: false, last_error: null, last_checked_at: inH(-0.05), credential_expires_at: null, buckets: [], lock: null, active_sessions: 0, grants: [] } as Account
    render(<AccountDrawer account={a} cap={undefined} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    await screen.findByRole("dialog", { name: "Old" })
    expect(screen.queryByRole("group", { name: /Routing priority/ })).toBeNull()
  })
})

// ------------------------------------------------------------------ model-group wording and the strip's next unlock

describe("model-group wording and the strip's next unlock", () => {
  const base: AccountCapacity = { ...RESTING_CAP, provider: "antigravity", routing_priority: "normal", binding: "family_seven_day:claude_gpt", usable_now_pct: 70, trapped_week_pct: 0 }
  const fam = (family: string, o: Partial<AccountCapacity["families"][number]>) => ({
    family,
    short_left_pct: 80,
    short_resets_at: inH(2),
    week_left_pct: 70,
    week_resets_at: inH(90),
    usable_now_pct: 70,
    trapped_week_pct: 0,
    eligible: true,
    ineligible_reason: null,
    ...o,
  })

  test("a group behind a full 5h window is waiting; a provider flag is unavailable; a gone week is spent", () => {
    const open = fam("claude_gpt", {})
    const five = fam("gemini", { short_left_pct: 0, usable_now_pct: 0, trapped_week_pct: 60, week_left_pct: 60, eligible: false, ineligible_reason: "EXHAUSTED:5h" })
    expect(scopeDivergence({ ...base, families: [five, open], exhausted_scopes: ["gemini"] })).toBe("Gemini waiting · Third-party models ready")
    const flagged = fam("gemini", { usable_now_pct: 0, eligible: false, ineligible_reason: "PLAN_BLOCKED" })
    expect(scopeDivergence({ ...base, families: [flagged, open], exhausted_scopes: ["gemini"] })).toBe("Gemini unavailable · Third-party models ready")
    const gone = fam("gemini", { week_left_pct: 0, usable_now_pct: 0, eligible: false, ineligible_reason: "EXHAUSTED:week" })
    expect(scopeDivergence({ ...base, families: [gone, open], exhausted_scopes: ["gemini"] })).toBe("Gemini spent · Third-party models ready")
    expect(scopeDivergence({ ...base, families: [gone, five, flagged, open].slice(0, 2), exhausted_scopes: ["gemini"] })).toMatch(/^Gemini spent/)
  })

  test("the strip's next unlock follows the lead while it has nothing usable, and names any other provider", () => {
    const nu = (at: string, label: string) => ({ at, account_id: label, account_label: label, kind: "waiting_5h" as const, adds_account_pct: 50, adds_pool_pct: 20 })
    const claude = { provider: "claude_code", usable_now_pct: 0, next_unlock: nu(inH(3), "Late") } as ProviderCapacity
    const codex = { provider: "codex", usable_now_pct: 40, next_unlock: nu(inH(1), "Soon") } as ProviderCapacity
    const snap = { generated_at: inH(0), providers: [claude, codex], accounts: [] } as PoolCapacitySnapshot
    expect(stripUnlock(snap, claude, NOW)).toMatchObject({ account_label: "Late", provider: "claude_code", other: false })
    // With something usable on the lead, the soonest across providers, marked as another provider's.
    expect(stripUnlock(snap, { ...claude, usable_now_pct: 30 }, NOW)).toMatchObject({ account_label: "Soon", provider: "codex", other: true })
    expect(stripUnlock(snap, codex, NOW)).toMatchObject({ account_label: "Soon", other: false })
  })

  test("the overview strip labels the unlock with its provider", async () => {
    render(<Overview />)
    await screen.findByRole("region", { name: "Codex" })
    const strip = document.querySelector(".strip")!
    // Codex has nothing usable in the demo and leads: its own unlock, said as Codex's.
    expect(strip).toHaveTextContent("Codex usable now")
    expect(strip).toHaveTextContent("Codex next unlock")
  })
})

// ------------------------------------------------------------------ activity log

describe("activity log", () => {
  test("paths, tones and plain summaries", () => {
    expect(eventsPath({ limit: 15 })).toBe("/api/events?limit=15")
    expect(eventsPath({ limit: 10, kind: "quota_lock", accountId: "a b", beforeId: 7 })).toBe("/api/events?limit=10&kind=quota_lock&account_id=a+b&before_id=7")
    expect(eventsPath({ limit: 10, kind: "all" })).toBe("/api/events?limit=10")
    expect(eventTone({ kind: "reset_redeemed", severity: "error" })).toBe("crit")
    expect(eventTone({ kind: "signin_alert", severity: "warn" })).toBe("crit")
    expect(eventTone({ kind: "quota_lock", severity: "warn" })).toBe("warn")
    expect(eventTone({ kind: "signin_alert", severity: "info" })).toBe("info")
    expect(plainSummary("LOCKED:Hard:raw upstream body")).toBe("Out of quota")
    expect(plainSummary("RESTING")).toBe("Resting")
    expect(plainSummary("OK, all good")).toBe("OK, all good")
    expect(plainSummary("  Switched a from b to c ")).toBe("Switched a from b to c")
  })

  test("the router's page renders summaries only: no detail, Signal only for errors and sign-in alerts", async () => {
    stubFetchWithDemo({ "GET /api/events": EVENTS_PAGE })
    render(<ActivityLog now={NOW} limit={15} filters label="Recent activity" />)
    const list = await screen.findByRole("list", { name: "Recent activity" })
    const items = within(list).getAllByRole("listitem")
    expect(items).toHaveLength(6)
    expect(items[0]).toHaveTextContent("A banked reset on OpenAI Pro #1 was turned down by the provider")
    expect(items[0]).toHaveTextContent("6m ago")
    expect(list.querySelectorAll(".dot-sig")).toHaveLength(2)
    expect(items[0]!.querySelector(".dot-sig")).not.toBeNull()
    expect(items[3]!.querySelector(".dot-sig")).not.toBeNull()
    expect(items[2]!.querySelector(".dot-sig")).toBeNull()
    expect(text()).not.toMatch(/REJECTED_BY_UPSTREAM|routing_priority|"from"|\{/)
    expect(text()).not.toMatch(JARGON)
    expect(screen.queryByRole("button", { name: /Show more/ })).toBeNull()
  })

  test("Overview: recent activity filters by kind and pages with Show more", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    const sec = (await screen.findByRole("heading", { name: "Recent activity" })).closest("section")!
    const list = await within(sec).findByRole("list", { name: "Recent activity" })
    expect(within(list).getAllByRole("listitem")).toHaveLength(15)
    expect(calls.some((c) => c.url === "/api/events?limit=15")).toBe(true)
    const filters = within(sec).getByRole("group", { name: "Recent activity: show" })
    expect(within(filters).getAllByRole("button").map((b) => b.textContent)).toEqual(["All", "Switches", "Quota locks", "Resets", "Paid API", "Sign-ins", "Controls", "Health"])
    await user.click(within(sec).getByRole("button", { name: "Show more recent activity" }))
    await waitFor(() => expect(within(list).getAllByRole("listitem").length).toBeGreaterThan(15))
    const more = calls.find((c) => c.url.startsWith("/api/events?limit=15&before_id="))
    expect(more).toBeDefined()
    // Page back until the demo history runs out.
    for (let i = 0; i < 10; i++) {
      const btn = within(sec).queryByRole("button", { name: "Show more recent activity" })
      if (!btn) break
      const n = within(list).getAllByRole("listitem").length
      await user.click(btn)
      await waitFor(() => expect(within(list).getAllByRole("listitem").length).toBeGreaterThan(n))
    }
    // Newest first, no repeats.
    const all = (await demoFetch<ActivityEventsPage>("GET", "/api/events?limit=200")).events
    expect(within(list).getAllByRole("listitem").map((li) => li.querySelector(".ev-t")!.textContent!.replace(/^Needs attention: /, ""))).toEqual(all.slice(0, within(list).getAllByRole("listitem").length).map((e) => e.summary))
    await waitFor(() => expect(within(sec).queryByRole("button", { name: "Show more recent activity" })).toBeNull())
    // A kind filter asks the router for that kind only.
    await user.click(within(filters).getByRole("button", { name: "Sign-ins" }))
    expect(within(filters).getByRole("button", { name: "Sign-ins" })).toHaveAttribute("aria-pressed", "true")
    await waitFor(() => expect(calls.some((c) => c.url === "/api/events?limit=15&kind=signin_alert")).toBe(true))
    await waitFor(() => {
      const items = within(list).getAllByRole("listitem")
      expect(items.length).toBeGreaterThan(0)
      for (const li of items) expect(li).toHaveTextContent(/signed in|verified|logins end/)
    })
    expect(text()).not.toMatch(JARGON)
  })

  test("the drawer shows one account's activity", async () => {
    const user = userEvent.setup()
    render(<Overview />)
    await openWallGroups()
    await user.click(await screen.findByRole("button", { name: "Claude Max #2 details" }))
    const drawer = await screen.findByRole("dialog", { name: "Claude Max #2" })
    const list = await within(drawer).findByRole("list", { name: "Activity on Claude Max #2" })
    expect(calls.some((c) => c.url === "/api/events?limit=10&account_id=cc-max-2")).toBe(true)
    const items = within(list).getAllByRole("listitem")
    expect(items.length).toBeGreaterThan(0)
    for (const li of items) expect(li).toHaveTextContent("Claude Max #2")
    for (const t of within(list).getAllByRole("time")) expect(t).toHaveAttribute("datetime")
  })

  test("Show more drops a page fetched under a first page that has since refreshed", async () => {
    const ev = (id: number) => ({ id, ts: inH(-id / 100), kind: "account_switch", severity: "info", summary: `Event ${id}` })
    const page = (ids: number[], next: number | null) => ({ events: ids.map(ev), has_more: next != null, next_before_id: next })
    const seen: string[] = []
    let firsts = 0
    let release: ((r: Response) => void) | undefined
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input)
        seen.push(url)
        if (url.includes("before_id=")) {
          if (!release) return new Promise<Response>((r) => (release = r))
          return new Response(JSON.stringify(page([8, 7, 6], 6)), { status: 200 })
        }
        firsts++
        // The refresh brings a newer event on top: the old cursor (8) would now skip event 8.
        return new Response(JSON.stringify(firsts === 1 ? page([10, 9, 8], 8) : page([11, 10, 9], 9)), { status: 200 })
      }),
    )
    const user = userEvent.setup()
    render(<ActivityLog now={NOW} limit={3} label="Recent activity" />)
    await screen.findByText("Event 8")
    await user.click(screen.getByRole("button", { name: "Show more recent activity" }))
    await waitFor(() => expect(release).toBeDefined())
    act(() => invalidate())
    await screen.findByText("Event 11")
    await act(async () => release!(new Response(JSON.stringify(page([7, 6, 5], 5)), { status: 200 })))
    await waitFor(() => expect(screen.getByRole("button", { name: "Show more recent activity" })).toBeEnabled())
    const shown = () => within(screen.getByRole("list", { name: "Recent activity" })).getAllByRole("listitem").map((li) => li.textContent)
    // The stale page is dropped: no 7, 6, 5 under 11, 10, 9 with 8 missing.
    expect(shown()).toHaveLength(3)
    expect(shown()[0]).toContain("Event 11")
    expect(screen.queryByText("Event 7")).toBeNull()
    expect(screen.queryByText("Event 5")).toBeNull()
    // The next Show more pages on from the new first page's cursor.
    await user.click(screen.getByRole("button", { name: "Show more recent activity" }))
    await screen.findByText("Event 8")
    expect(seen.filter((u) => u.includes("before_id="))).toEqual(["/api/events?limit=3&before_id=8", "/api/events?limit=3&before_id=9"])
    expect(shown()).toHaveLength(6)
  })

  test("the demo validates and pages like the router", async () => {
    const p1 = await demoFetch<ActivityEventsPage>("GET", "/api/events?limit=5")
    expect(p1.events).toHaveLength(5)
    expect(p1.has_more).toBe(true)
    expect(p1.next_before_id).toBe(p1.events[4]!.id)
    const p2 = await demoFetch<ActivityEventsPage>("GET", `/api/events?limit=5&before_id=${p1.next_before_id}`)
    expect(p2.events[0]!.id).toBeLessThan(p1.events[4]!.id)
    const kinds = new Set((await demoFetch<ActivityEventsPage>("GET", "/api/events?limit=200")).events.map((e) => e.kind))
    expect([...kinds].sort()).toEqual(["account_control", "account_health", "account_switch", "paid_api_spill", "quota_lock", "reset_redeemed", "signin_alert"])
    await expect(demoFetch("GET", "/api/events?kind=nope")).rejects.toMatchObject({ status: 400 })
  })
})

// ------------------------------------------------------------------ forecast what-if and reset preview

describe("forecast what-if", () => {
  test("paths and words", () => {
    expect(forecastPath("168", "all", "all", { demand: "2", offline: ["b", "a"], preview: "g 1" })).toBe(
      "/api/forecast?horizon_hours=168&demand_multiplier=2&offline_accounts=a%2Cb&preview_grant_id=g+1",
    )
    expect(forecastPath("24", "codex", "all", { demand: "1", offline: [], preview: null })).toBe("/api/forecast?horizon_hours=24&provider=codex")
    expect(whatIfActive({ demand: "1", offline: [], preview: null })).toBe(false)
    expect(whatIfActive({ demand: "1.5", offline: [], preview: null })).toBe(true)
    expect(span(52)).toBe("2d 4h")
    expect(span(72)).toBe("3d")
    expect(firstShort(null, "7d")).toBe("not within 7d")
    expect(firstShort(0, "7d")).toBe("now")
    expect(firstShort(91, "7d")).toBe("in 3d 19h")
    expect(coveredDelta(5)).toBe("+5h")
    expect(coveredDelta(-26)).toBe("−1d 2h")
    expect(coveredDelta(0.2)).toBe("No change")
    expect(paidDelta(-38.2)).toBe("−$38")
    expect(paidDelta(12)).toBe("+$12")
  })

  test("a what-if without a reset draws one line and keeps runway apart from covered hours", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    expect(document.querySelector(".legend")).toHaveTextContent("Usable, with resets")
    await user.click(screen.getByRole("radio", { name: "2×" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/forecast?horizon_hours=168&demand_multiplier=2")).toBe(true))
    const panel = await screen.findByRole("region", { name: "What-if result" })
    await waitFor(() => expect(within(panel).getByText("First short hour")).toBeInTheDocument())
    expect(within(panel).getByText("Covered hours")).toBeInTheDocument()
    // The headline counts covered hours; "runway" is the first short hour, never the headline's word.
    const sum = panel.querySelector(".wi-sum")!.textContent!
    expect(sum).toMatch(/covered/)
    expect(sum).not.toMatch(/runway/i)
    expect(within(panel).getByText("Compared with the live forecast")).toBeInTheDocument()
    // No separate "with resets" line while no reset is previewed.
    await waitFor(() => expect(document.querySelector(".legend")).not.toHaveTextContent(/resets/))
    expect(document.querySelector("path.ghost")).toBeNull()
    expect(document.querySelectorAll(".fchart line.mark")).toHaveLength(0)
    // Accounts offline, scoped to the provider shown.
    await user.click(screen.getByRole("button", { name: /Take accounts offline/ }))
    await user.click(screen.getByRole("button", { name: "OpenAI Pro #1" }))
    await waitFor(() => expect(calls.some((c) => c.url.includes("offline_accounts=codex-pro-1"))).toBe(true))
    expect(screen.getByRole("button", { name: /Take accounts offline/ })).toHaveTextContent("1 off")
    await user.click(within(panel).getByRole("button", { name: "Reset what-if" }))
    await waitFor(() => expect(screen.queryByRole("region", { name: "What-if result" })).toBeNull())
    expect(screen.getByRole("radio", { name: "Normal" })).toBeChecked()
    expect(text()).not.toMatch(JARGON)
  })

  test("covered-hours headlines: from the figures, paid API only when there is any", () => {
    const d = { hours_gained: 10, paid_api_before_usd: 50, paid_api_after_usd: 12, paid_api_delta_usd: -38 }
    expect(coveredHeadline(d)).toBe("+10h covered · −$38 paid API")
    expect(coveredHeadline({ ...d, hours_gained: -26, paid_api_delta_usd: 12.4 })).toBe("−1d 2h covered · +$12 paid API")
    expect(coveredHeadline({ ...d, hours_gained: 0.3, paid_api_delta_usd: 0.2 })).toBe("Same covered hours · same paid API")
    expect(coveredHeadline({ hours_gained: 52, paid_api_before_usd: 0, paid_api_after_usd: 0, paid_api_delta_usd: 0 })).toBe("+2d 4h covered")
    // A reset that applies now is worded from its figures, keeping the hold note; any other sentence is the router's.
    expect(previewHeadline(PREVIEW)).toBe("Using it now: +19h covered · −$210 paid API")
    expect(previewHeadline({ ...PREVIEW, on_hold: true, summary: PREVIEW.summary + HOLD_NOTE })).toBe(`Using it now: +19h covered · −$210 paid API${HOLD_NOTE}`)
    const resting = "This account is set to rest: using this reset refills it, but nothing draws on it until it is back in rotation."
    expect(previewHeadline({ ...PREVIEW, summary: resting })).toBe(resting)
    const cannot = "This reset cannot be used right now (paused, expired, cooling down or used up)."
    expect(previewHeadline({ ...PREVIEW, redeemable_now: false, summary: cannot })).toBe(cannot)
    expect(previewHeadline({ ...PREVIEW, redeemable_now: false })).toBe(PREVIEW.summary)
  })

  test("a what-if that fails says so instead of showing the last one's figures", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    await user.click(screen.getByRole("radio", { name: "2×" }))
    const panel = await screen.findByRole("region", { name: "What-if result" })
    await waitFor(() => expect(within(panel).getByText("Covered hours")).toBeInTheDocument())
    // The router turns down an account it doesn't know (404); the reply on screen is still the 2× one.
    const demo = globalThis.fetch
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) =>
      String(input).includes("offline_accounts=")
        ? new Response(JSON.stringify({ error: { type: "not_found", message: "That account wasn't found." } }), { status: 404 })
        : demo(input, init),
    )
    await user.click(screen.getByRole("button", { name: /Take accounts offline/ }))
    await user.click(screen.getByRole("button", { name: "OpenAI Pro #1" }))
    const err = await within(panel).findByRole("alert")
    expect(err).toHaveTextContent("This what-if couldn't run.")
    expect(within(panel).queryByText("Covered hours")).toBeNull()
    expect(panel.querySelector(".wi-sum")).toBeNull()
    expect(within(panel).queryByText("This router can't run a what-if yet.")).toBeNull()
    expect(within(panel).getByRole("button", { name: "Reset what-if" })).toBeInTheDocument()
  })

  test("the demo answers a what-if like the router", async () => {
    const live = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    expect(live.what_if).toBeUndefined()
    const f = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168&demand_multiplier=2&offline_accounts=codex-pro-1")
    expect(f.what_if).toMatchObject({ demand_multiplier: 2, offline_accounts: ["codex-pro-1"], preview_grant_id: null })
    expect(f.what_if!.delta.hours_gained).toBeLessThanOrEqual(0)
    // Without a previewed reset both lines are the what-if.
    for (const pts of Object.values(f.series)) for (const p of pts!) expect(p.usable_pct_with).toBe(p.usable_pct_without)
    await expect(demoFetch("GET", "/api/forecast?horizon_hours=24&demand_multiplier=9")).rejects.toMatchObject({ status: 400 })
  })
})

describe("preview reset", () => {
  const resetsBefore = async () => (await demoFetch<ResetsResponse>("GET", "/api/resets")).recent_redemptions.length
  const readPolicy = async () => (await demoFetch<ResetsResponse>("GET", "/api/resets")).policy!

  // Several tests change the shared demo policy. Put the starting policy back after every test, pass or fail, so a
  // failed assertion never leaks a hold or a turned-off Auto-consume into the next test.
  let startPolicy: ResetPolicy
  beforeAll(async () => {
    startPolicy = await readPolicy()
  })
  afterEach(async () => {
    // Unmount first so nothing on screen posts again. The read below lands after any policy post already sent,
    // because demoFetch answers every request after the same fixed 140 ms delay, in the order they were sent.
    cleanup()
    const now = await readPolicy()
    const set = (body: Record<string, unknown>) => demoFetch("POST", "/api/resets/policy", body)
    if (now.auto_consume_enabled !== startPolicy.auto_consume_enabled) await set({ auto_consume_enabled: startPolicy.auto_consume_enabled })
    for (const provider of new Set([...Object.keys(now.per_provider), ...Object.keys(startPolicy.per_provider)]) as Set<keyof ResetPolicy["per_provider"]>) {
      const want = startPolicy.per_provider[provider] ?? "inherit"
      if ((now.per_provider[provider] ?? "inherit") !== want) await set({ provider, mode: want })
    }
    for (const grant_id of new Set([...Object.keys(now.per_grant), ...Object.keys(startPolicy.per_grant)])) {
      const want = startPolicy.per_grant[grant_id] ?? "inherit"
      if ((now.per_grant[grant_id] ?? "inherit") !== want) await set({ grant_id, mode: want })
    }
    expect(await readPolicy()).toEqual(startPolicy)
  })

  test("previews read-only, shows the figures, and charts the reset on request", async () => {
    const user = userEvent.setup()
    const before = await resetsBefore()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    const post = calls.find((c) => c.method === "POST" && c.url === "/api/resets/g-cc1-weekly/spend?dry_run=1")!
    // A read-only forecast proved the router knows dry runs before anything was posted.
    const probe = calls.findIndex((c) => c.method === "GET" && c.url === "/api/forecast?horizon_hours=1&preview_grant_id=g-cc1-weekly")
    expect(probe).toBeGreaterThanOrEqual(0)
    expect(probe).toBeLessThan(calls.indexOf(post))
    expect(out.querySelector("b")!.textContent).toMatch(/^Using it now: .*covered/)
    expect(out.querySelector("b")!.textContent).not.toMatch(/runway/i)
    expect(post.headers["X-Pill-Router-CSRF"]).toBe("1")
    expect(post.headers["Content-Type"]).toBe("application/json")
    expect(within(out).getByText("First short hour")).toBeInTheDocument()
    expect(within(out).getByText("Covered hours")).toBeInTheDocument()
    // Nothing spent: no confirmation, no redemption, the grant is still there.
    expect(screen.queryByRole("alertdialog")).toBeNull()
    expect(await resetsBefore()).toBe(before)
    const accts = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    expect(accts.accounts.find((a) => a.id === "cc-max-1")!.grants.some((g) => g.id === "g-cc1-weekly")).toBe(true)
    // Show on chart previews it in the forecast, compared with the same what-if without it.
    await user.click(within(out).getByRole("button", { name: "Show on chart: Weekly reset on Claude Max #1" }))
    await waitFor(() => expect(calls.some((c) => c.url.includes("preview_grant_id=g-cc1-weekly"))).toBe(true))
    await waitFor(() => expect(document.querySelector(".legend")).toHaveTextContent("Usable, with this reset"))
    const panel = await screen.findByRole("region", { name: "What-if result" })
    await waitFor(() => expect(within(panel).getByText("Compared with the live forecast")).toBeInTheDocument())
    // Use reset still asks first.
    await user.click(within(row).getByRole("button", { name: "Use reset: Weekly reset on Claude Max #1" }))
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument()
  })

  test("the router's preview: a covered-hours headline, both runway figures apart, the paid API change, and a hold notice", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": { ...PREVIEW, on_hold: true, summary: PREVIEW.summary + HOLD_NOTE } })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    const head = out.querySelector("b")!.textContent!
    expect(head).toBe(`Using it now: +19h covered · −$210 paid API${HOLD_NOTE}`)
    expect(head).not.toMatch(/runway/i)
    expect(out).toHaveTextContent("in 3d 19h → in 4d 14h")
    expect(out).toHaveTextContent("+19h")
    expect(out).toHaveTextContent("$241 → $30")
    expect(out).toHaveTextContent("On hold")
    expect(out).not.toHaveTextContent("Can't be used right now")
    await user.click(within(row).getByRole("button", { name: "Hide preview: Weekly reset on Claude Max #1" }))
    expect(within(row).queryByRole("region")).toBeNull()
  })

  test("a reset that can't be used now keeps the router's own sentence", async () => {
    const cannot = "This reset cannot be used right now (paused, expired, cooling down or used up)."
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": { ...PREVIEW, redeemable_now: false, hours_gained: 0, runway_after_hours: 91, paid_api_after_usd: 240.5, paid_api_delta_usd: 0, summary: cannot } })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    expect(out.querySelector("b")!.textContent).toBe(cannot)
    expect(out).toHaveTextContent("Can't be used right now")
  })

  test("an older router: a read-only forecast with no what-if, so nothing is ever posted", async () => {
    const live = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    expect(live.what_if).toBeUndefined()
    // Every forecast answers like a router from before what-if: the query is ignored, no `what_if`.
    calls = stubFetchWithDemo({ "GET /api/forecast": live })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    expect(out).toHaveTextContent("Previewing a reset needs a newer router.")
    expect(out).not.toHaveTextContent("Covered hours")
    const probes = () => calls.filter((c) => c.method === "GET" && c.url === "/api/forecast?horizon_hours=1&preview_grant_id=g-cc1-weekly")
    const spends = () => calls.filter((c) => c.method === "POST" && c.url.includes("/spend"))
    expect(probes()).toHaveLength(1)
    expect(spends()).toHaveLength(0)
    // Nothing is remembered: every try checks again, and still posts nothing.
    await user.click(within(row).getByRole("button", { name: "Hide preview: Weekly reset on Claude Max #1" }))
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    expect(await within(row).findByText("Previewing a reset needs a newer router.")).toBeInTheDocument()
    expect(probes()).toHaveLength(2)
    const other = (await screen.findByText("Week restart · OpenAI Pro #1")).closest(".row") as HTMLElement
    await user.click(within(other).getByRole("button", { name: "Preview reset: Week restart on OpenAI Pro #1" }))
    expect(await within(other).findByText("Previewing a reset needs a newer router.")).toBeInTheDocument()
    expect(calls.filter((c) => c.url.startsWith("/api/forecast?horizon_hours=1&"))).toHaveLength(3)
    expect(spends()).toHaveLength(0)
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("a reply that isn't a dry run is a loud error, never a preview", async () => {
    calls = stubFetchWithDemo({ "POST /api/resets/g-cc1-weekly/spend": { redemption: { request_id: "r-1", status: "redeemed" } } })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    await waitFor(() =>
      expect(toastMock.error).toHaveBeenCalledWith("Couldn't preview this reset", { description: "The router didn't answer with a preview. Check Recent in case the reset was used." }),
    )
    expect(within(row).queryByRole("region")).toBeNull()
    expect(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" })).toBeEnabled()
    expect(row).not.toHaveTextContent(/Same, not within|No change/)
  })

  test("a what-if already answered is no proof: every preview checks first", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    await user.click(screen.getByRole("radio", { name: "2×" }))
    const panel = await screen.findByRole("region", { name: "What-if result" })
    await waitFor(() => expect(within(panel).getByText("Covered hours")).toBeInTheDocument())
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    const probeUrl = "/api/forecast?horizon_hours=1&preview_grant_id=g-cc1-weekly"
    const postUrl = "/api/resets/g-cc1-weekly/spend?dry_run=1"
    for (let n = 1; n <= 2; n++) {
      await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
      await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
      const probes = calls.flatMap((c, k) => (c.method === "GET" && c.url === probeUrl ? [k] : []))
      const posts = calls.flatMap((c, k) => (c.method === "POST" && c.url === postUrl ? [k] : []))
      expect(probes).toHaveLength(n)
      expect(posts).toHaveLength(n)
      expect(probes[n - 1]!).toBeLessThan(posts[n - 1]!)
      await user.click(within(row).getByRole("button", { name: "Hide preview: Weekly reset on Claude Max #1" }))
    }
  })

  test("a rollback under an open tab: once forecasts lose the what-if, a preview posts nothing", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    const open = () => user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    await open()
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    expect(within(out).getByText("Covered hours")).toBeInTheDocument()
    const first = calls.find((c) => c.method === "POST" && c.url === "/api/resets/g-cc1-weekly/spend?dry_run=1")
    expect(first).toBeDefined()
    await user.click(within(row).getByRole("button", { name: "Hide preview: Weekly reset on Claude Max #1" }))
    // The router is rolled back: forecasts answer with no what-if, and a spend would really spend.
    const live = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    expect(live.what_if).toBeUndefined()
    const after = stubFetchWithDemo({ "GET /api/forecast": live })
    await open()
    expect(await within(row).findByText("Previewing a reset needs a newer router.")).toBeInTheDocument()
    expect(after.filter((c) => c.method === "GET" && c.url === "/api/forecast?horizon_hours=1&preview_grant_id=g-cc1-weekly")).toHaveLength(1)
    expect(after.filter((c) => c.method === "POST" && c.url.includes("/spend"))).toHaveLength(0)
    expect(within(row).queryByText("Covered hours")).toBeNull()
    expect(toastMock.error).not.toHaveBeenCalled()
  })

  test("a preview reply that lands after a policy change is dropped", async () => {
    const inner = globalThis.fetch
    let release!: () => void
    const gate = new Promise<void>((r) => (release = r))
    let held = false
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).includes("/spend?dry_run=1")) {
        held = true
        await gate
      }
      return inner(input, init)
    })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    const button = () => within(row).getByRole("button", { name: /^(Preview reset|Hide preview): Weekly reset on Claude Max #1$/ })
    await user.click(button())
    await waitFor(() => expect(held).toBe(true))
    expect(button()).toBeDisabled()
    const policy = within(row).getByRole("radiogroup", { name: "Policy for Weekly reset on Claude Max #1" })
    await user.click(within(policy).getByRole("radio", { name: "Hold" }))
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/resets/policy")).toBe(true))
    expect(button()).toBeEnabled()
    release()
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/resets/g-cc1-weekly/spend?dry_run=1")).toBe(true))
    // Let the late reply settle: it must not open a preview read under the old policy.
    await new Promise((r) => setTimeout(r, 50))
    expect(within(row).queryByRole("region")).toBeNull()
    expect(button()).toHaveAccessibleName("Preview reset: Weekly reset on Claude Max #1")
    expect(button()).toHaveAttribute("aria-expanded", "false")
    expect(button()).toBeEnabled()
    expect(toastMock.error).not.toHaveBeenCalled()
    await waitFor(() => expect(within(policy).getByRole("radio", { name: "Hold" })).toBeChecked())
  })

  test("the preview is labelled with the planner's horizon, not the chart's", async () => {
    const resets = await demoFetch<ResetsResponse>("GET", "/api/resets")
    calls = stubFetchWithDemo({ "GET /api/resets": { ...resets, plan: { ...resets.plan, horizon_hours: 336 } } })
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    await user.click(screen.getByRole("radio", { name: "24h" }))
    await waitFor(() => expect(screen.getByRole("heading", { level: 2, name: /next 24h$/ })).toBeInTheDocument())
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    expect(out).toHaveTextContent("across the next 14d")
    expect(out).not.toHaveTextContent("24h")
  })

  test("a policy change on the row closes its preview, so no stale hold note stays", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    expect(out).not.toHaveTextContent("On hold")
    const policy = within(row).getByRole("radiogroup", { name: "Policy for Weekly reset on Claude Max #1" })
    await user.click(within(policy).getByRole("radio", { name: "Hold" }))
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/resets/policy")).toBe(true))
    expect(within(row).queryByRole("region")).toBeNull()
    expect(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" })).toHaveAttribute("aria-expanded", "false")
    await waitFor(() => expect(within(policy).getByRole("radio", { name: "Hold" })).toBeChecked())
  })

  // A preview is read under one policy and one grant state. Changing the policy anywhere (Auto-consume, the provider),
  // using a reset, or a reload that changes the previewed grant makes an open preview stale, so it closes.
  const NAME = "Weekly reset on Claude Max #1"
  const forecastGets = (from: number) => calls.slice(from).filter((c) => c.method === "GET" && c.url.startsWith("/api/forecast?horizon_hours=168"))
  const autoConsume = () => screen.getByRole("switch", { name: "Auto-consume" })
  const providerPolicy = () => screen.getByRole("radiogroup", { name: "Policy for Claude Code" })

  /** A 2× what-if with Claude Max #2 offline, and Weekly reset on Claude Max #1 previewed and on the chart. */
  async function previewOnChart(user: ReturnType<typeof userEvent.setup>) {
    render(<Forecast />)
    await screen.findByRole("slider")
    await user.click(screen.getByRole("radio", { name: "2×" }))
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: `Preview reset: ${NAME}` }))
    const out = await within(row).findByRole("region", { name: `Preview: ${NAME}` })
    await user.click(within(out).getByRole("button", { name: `Show on chart: ${NAME}` }))
    await user.click(screen.getByRole("button", { name: /Take accounts offline/ }))
    await user.click(within(screen.getByRole("group", { name: "Accounts to take offline" })).getByRole("button", { name: "Claude Max #2" }))
    await waitFor(() => expect(forecastGets(0).some((c) => c.url.includes("demand_multiplier=2") && c.url.includes("offline_accounts=cc-max-2") && c.url.includes("preview_grant_id=g-cc1-weekly"))).toBe(true))
    return row
  }

  /**
   * The preview is closed, off the chart, and the rest of the what-if is still on. With `from`, no forecast asked
   * for the preview after it (a policy change clears it before anything reloads).
   */
  async function expectClosedKeepingWhatIf(row: HTMLElement, from?: number) {
    expect(within(row).queryByRole("region")).toBeNull()
    const button = within(row).getByRole("button", { name: `Preview reset: ${NAME}` })
    expect(button).toHaveAttribute("aria-expanded", "false")
    expect(button).toBeEnabled()
    await waitFor(() => {
      const last = forecastGets(0).at(-1)!.url
      expect(last).toContain("demand_multiplier=2")
      expect(last).toContain("offline_accounts=cc-max-2")
      expect(last).not.toContain("preview_grant_id=")
    })
    if (from !== undefined) expect(forecastGets(from).some((c) => c.url.includes("preview_grant_id="))).toBe(false)
    await waitFor(() => expect(document.querySelector(".legend")).not.toHaveTextContent("with this reset"))
    expect(screen.getByRole("radio", { name: "2×" })).toBeChecked()
    expect(screen.getByRole("button", { name: /Take accounts offline/ })).toHaveTextContent("1 off")
    expect(screen.getByRole("region", { name: "What-if result" })).toBeInTheDocument()
  }

  test("turning Auto-consume off closes an open preview and takes it off the chart, keeping the what-if", async () => {
    const user = userEvent.setup()
    const row = await previewOnChart(user)
    expect(autoConsume()).toBeChecked()
    const from = calls.length
    await user.click(autoConsume())
    await expectClosedKeepingWhatIf(row, from)
    await waitFor(() => expect(autoConsume()).not.toBeChecked())
  })

  test("a provider policy change closes an open preview and takes it off the chart, keeping the what-if", async () => {
    const user = userEvent.setup()
    const row = await previewOnChart(user)
    expect(within(providerPolicy()).getByRole("radio", { name: "Default" })).toBeChecked()
    const from = calls.length
    await user.click(within(providerPolicy()).getByRole("radio", { name: "Hold" }))
    await expectClosedKeepingWhatIf(row, from)
    await waitFor(() => expect(within(providerPolicy()).getByRole("radio", { name: "Hold" })).toBeChecked())
  })

  // Using any reset changes the banked resets every preview was read under, so it closes the open preview even when
  // the reset used is on another row.
  test.each([
    { which: "the previewed reset", label: NAME, grantId: "g-cc1-weekly" },
    { which: "another reset", label: "Week restart on OpenAI Pro #1", grantId: "g-codex1-restart" },
  ])("confirming Use reset on $which closes an open preview and takes it off the chart, keeping the what-if", async ({ label, grantId }) => {
    // Answer every real spend here, whatever its grant, query or encoding, so the shared demo keeps its resets for
    // later tests. Only read-only previews (dry_run=1) reach the demo.
    const ACCOUNT: Record<string, string> = { "g-cc1-weekly": "cc-max-1", "g-codex1-restart": "codex-pro-1" }
    const inner = globalThis.fetch
    const spends: string[] = []
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase()
      const url = new URL(input instanceof Request ? input.url : String(input), "http://router.test")
      const spend = /^\/api\/resets\/([^/]+)\/spend\/?$/.exec(url.pathname)
      const dryRun = ["1", "true"].includes(url.searchParams.get("dry_run") ?? "")
      if (method === "POST" && spend && !dryRun) {
        const grant_id = decodeURIComponent(spend[1]!)
        spends.push(grant_id)
        const redemption = { request_id: `r-use-${grant_id}`, grant_id, account_id: ACCOUNT[grant_id] ?? "unknown", status: "redeemed", detail: "Limits cleared", attempts: 1, trigger: "manual", created_at: inH(0), updated_at: inH(0) }
        return new Response(JSON.stringify({ redemption }), { status: 200, headers: { "Content-Type": "application/json" } })
      }
      return inner(input, init)
    })
    const user = userEvent.setup()
    const row = await previewOnChart(user)
    await waitFor(() => expect(document.querySelector(".legend")).toHaveTextContent("Usable, with this reset"))
    await user.click(screen.getByRole("button", { name: `Use reset: ${label}` }))
    const dlg = await screen.findByRole("alertdialog")
    // Opening the confirmation alone changes nothing: the preview stays open and on the chart.
    expect(within(row).getByRole("region", { name: `Preview: ${NAME}`, hidden: true })).toBeInTheDocument()
    expect(within(row).getByRole("button", { name: `Show on chart: ${NAME}`, hidden: true })).toHaveAttribute("aria-pressed", "true")
    expect(document.querySelector(".legend")).toHaveTextContent("Usable, with this reset")
    expect(spends).toHaveLength(0)
    const from = calls.length
    await user.click(within(dlg).getByRole("button", { name: "Use reset" }))
    await waitFor(() => expect(spends).toEqual([grantId]))
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    await expectClosedKeepingWhatIf(row, from)
    // Show on chart goes with the preview.
    expect(within(row).queryByRole("button", { name: `Show on chart: ${NAME}`, hidden: true })).toBeNull()
    await waitFor(() => expect(toastMock).toHaveBeenCalledWith("Reset spent", { description: "Limits cleared" }))
    expect(calls.some((c) => c.url === "/api/resets/policy")).toBe(false)
    expect(spends).toEqual([grantId])
  })

  test.each([
    {
      what: "Auto-consume is turned off",
      change: async (user: ReturnType<typeof userEvent.setup>) => user.click(autoConsume()),
      applied: () => expect(autoConsume()).not.toBeChecked(),
    },
    {
      what: "the provider's policy changes",
      change: async (user: ReturnType<typeof userEvent.setup>) => user.click(within(providerPolicy()).getByRole("radio", { name: "Hold" })),
      applied: () => expect(within(providerPolicy()).getByRole("radio", { name: "Hold" })).toBeChecked(),
    },
  ])("a preview reply that lands after $what is dropped", async ({ change, applied }) => {
    const inner = globalThis.fetch
    let release!: () => void
    const gate = new Promise<void>((r) => (release = r))
    let held = false
    let answered = false
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).includes("/spend?dry_run=1")) {
        held = true
        await gate
        const res = await inner(input, init)
        answered = true
        return res
      }
      return inner(input, init)
    })
    const user = userEvent.setup()
    render(<Forecast />)
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    const button = () => within(row).getByRole("button", { name: new RegExp(`^(Preview reset|Hide preview): ${NAME}$`) })
    await user.click(button())
    await waitFor(() => expect(held).toBe(true))
    expect(button()).toBeDisabled()
    await change(user)
    await waitFor(() => expect(calls.some((c) => c.method === "POST" && c.url === "/api/resets/policy")).toBe(true))
    expect(button()).toBeEnabled()
    release()
    await waitFor(() => expect(answered).toBe(true))
    // Let the late reply settle: it must not open a preview read under the old policy.
    await new Promise((r) => setTimeout(r, 50))
    expect(within(row).queryByRole("region")).toBeNull()
    expect(button()).toHaveAccessibleName(`Preview reset: ${NAME}`)
    expect(button()).toHaveAttribute("aria-expanded", "false")
    expect(button()).toBeEnabled()
    expect(toastMock.error).not.toHaveBeenCalled()
    await waitFor(applied)
  })

  test.each([
    { what: "stops being usable now", patch: { usable_now: false } },
    { what: "is put on hold", patch: { effective_mode: "hold" as const } },
  ])("a reload where the previewed grant $what closes the preview and takes it off the chart", async ({ patch }) => {
    const user = userEvent.setup()
    const row = await previewOnChart(user)
    // A reload that changes nothing leaves the preview open.
    await act(async () => invalidate())
    await waitFor(() => expect(calls.filter((c) => c.method === "GET" && c.url === "/api/accounts").length).toBeGreaterThan(1))
    expect(within(row).getByRole("region", { name: `Preview: ${NAME}` })).toBeInTheDocument()
    // The same grant, changed outside this view (the planner, another tab): only the reload says so.
    const live = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    const changed = { accounts: live.accounts.map((a) => ({ ...a, grants: a.grants.map((g) => (g.id === "g-cc1-weekly" ? { ...g, ...patch } : g)) })) }
    calls = stubFetchWithDemo({ "GET /api/accounts": changed })
    await act(async () => invalidate())
    await waitFor(() => expect(within(row).queryByRole("region")).toBeNull())
    await expectClosedKeepingWhatIf(row)
    // No policy was posted: the reload alone closed it.
    expect(calls.some((c) => c.url === "/api/resets/policy")).toBe(false)
  })

  test("a previewed reset on top of another what-if says what it is compared with", async () => {
    const user = userEvent.setup()
    render(<Forecast />)
    await screen.findByRole("slider")
    await user.click(screen.getByRole("radio", { name: "2×" }))
    const panel = await screen.findByRole("region", { name: "What-if result" })
    await waitFor(() => expect(within(panel).getByText("Compared with the live forecast")).toBeInTheDocument())
    await openGroups()
    const row = (await screen.findByText("Weekly reset · Claude Max #1")).closest(".row") as HTMLElement
    await user.click(within(row).getByRole("button", { name: "Preview reset: Weekly reset on Claude Max #1" }))
    const out = await within(row).findByRole("region", { name: "Preview: Weekly reset on Claude Max #1" })
    await user.click(within(out).getByRole("button", { name: "Show on chart: Weekly reset on Claude Max #1" }))
    await waitFor(() => expect(calls.some((c) => c.url.includes("demand_multiplier=2") && c.url.includes("preview_grant_id=g-cc1-weekly"))).toBe(true))
    await waitFor(() => expect(within(panel).getByText("Compared with the same what-if without this reset")).toBeInTheDocument())
    expect(within(panel).queryByText("Compared with the live forecast")).toBeNull()
  })

  test("the demo previews a held grant without spending it", async () => {
    const p = await demoFetch<ResetPreview>("POST", "/api/resets/g-cc5-fable/spend?dry_run=1")
    expect(p).toMatchObject({ dry_run: true, grant_id: "g-cc5-fable", on_hold: true })
    expect(p.summary).toMatch(/on hold/)
    // Worded like the router: "Using it now: …" and the hold note with no closing stop.
    expect(p.summary).toMatch(/^Using it now: /)
    expect(p.summary.endsWith(HOLD_NOTE)).toBe(true)
    const ok = await demoFetch<ResetPreview>("POST", "/api/resets/g-codex1-restart/spend?dry_run=1")
    expect(ok).toMatchObject({ on_hold: false, redeemable_now: true })
    // A turned-off account gets the router's own sentence.
    await demoFetch("PATCH", "/api/accounts/codex-pro-1", { enabled: false })
    try {
      const off = await demoFetch<ResetPreview>("POST", "/api/resets/g-codex1-restart/spend?dry_run=1")
      expect(off.summary).toBe("This account is turned off or needs sign-in: using this reset refills it, but nothing draws on it until it is active again.")
    } finally {
      await demoFetch("PATCH", "/api/accounts/codex-pro-1", { enabled: true })
    }
    const accts = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    expect(accts.accounts.flatMap((a) => a.grants.map((g) => g.id))).toEqual(expect.arrayContaining(["g-cc5-fable", "g-codex1-restart"]))
  })

  test("the chart readout names what the dashed line is", () => {
    const p = { t: inH(1), usable_pct_with: 60, usable_pct_without: 20, demand_usd: 3, outcome_with: "covered", ready_count_with: 2, waiting_5h_count_with: 0, spent_count_with: 0 } as Parameters<typeof hourReadout>[0]
    expect(hourReadout(p, NOW)).toMatch(/20% without resets/)
    expect(hourReadout(p, NOW, "preview")).toMatch(/20% without this reset/)
    expect(hourReadout(p, NOW, "none")).not.toMatch(/without/)
  })
})

// ------------------------------------------------------------------ group empty state with every provider

describe("forecast group empty state", () => {
  test("a group no account reports reads the same empty state with every provider", async () => {
    const live = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    stubFetchWithDemo({ "GET /api/forecast": { ...live, provider: null, group: "fable", series: {}, model_groups: [] } })
    render(<Forecast />)
    expect(await screen.findByText("No account has a Fable limit.")).toBeInTheDocument()
    expect(screen.getByRole("button", { name: "All models" })).toBeInTheDocument()
    expect(screen.queryByText(/No usage history yet/)).toBeNull()
  })
})

// ------------------------------------------------------------------ Direction C and hygiene guards

describe("Direction C guards for the new surfaces", () => {
  const css = () => read("../styles/app.css")
  const section = (src: string) => uncomment(src.slice(src.indexOf("routing priority, activity, what-if"), src.indexOf("@media (prefers-reduced-motion")))

  test("colours are tokens only, nothing under 12px, flat panels", () => {
    // Direction C allows exactly these: a Signal ring on focus, a popup's overlay shadow, and taking a shadow away.
    // Only those declarations are dropped; every other line of those rules is still checked.
    const s = section(css())
      .replace(/([^{}]*:focus-(?:visible|within)[^{}]*\{)([^{}]*)\}/g, (_, sel: string, body: string) => `${sel}${body.replace(/outline: 2px solid var\(--sig\);/g, "")}}`)
      .replace(/(\.am-menu \{[^{}]*?)box-shadow:\s*inset 0 0 0 1px var\(--edge-strong\),\s*var\(--overlay-shadow\);/g, "$1")
      .replace(/box-shadow: none;/g, "")
    expect(s.length).toBeGreaterThan(500)
    expect(s).not.toMatch(/#[0-9a-fA-F]{3,8}\b/)
    expect(s).not.toMatch(/box-shadow|gradient/)
    for (const [, n] of s.matchAll(/font-size:\s*(\d+)px/g)) expect(Number(n)).toBeGreaterThanOrEqual(12)
    expect(s).not.toMatch(/--sig/)
  })

  test("coarse hit boxes never overlap: gate footers, the routes action row, wrapped filters and plan rows", () => {
    const src = uncomment(css())
    const coarse = [...src.matchAll(/@media \(pointer: coarse\) and \(min-width: 769px\) \{([\s\S]*?)\n\}/g)].map((m) => m[1]).join("\n")
    const rule = (sel: string, prop: string) => {
      let v: string | undefined
      for (const [, s = "", body = ""] of coarse.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
        if (!s.split(",").some((x) => x.trim() === sel)) continue
        for (const [, p = "", val = ""] of body.matchAll(/([a-z-]+)\s*:\s*([^;]+);/g)) if (p === prop) v = val.trim()
      }
      return v
    }
    // Buttons reach 8-9px past their edge, toggles 8px: two facing overhangs need 16px.
    expect(rule(".gate .foot", "gap")).toBe("16px")
    expect(rule(".ctrl-row", "row-gap")).toBe("16px")
    expect(rule(".chips", "row-gap")).toBe("16px")
    // Plan-row actions wrap on tablets: Preview reset and Use reset over the policy control.
    expect(rule(".plan .acts", "row-gap")).toBe("16px")
    expect(rule(".prov .acts", "row-gap")).toBe("16px")
    // The guide note link grows its tap height on touch without changing the line.
    expect(src).toMatch(/@media \(pointer: coarse\) \{\s*\.guide-note a \{\s*padding-block: 14px;/)
  })

  test("no protocol jargon in the new copy", () => {
    const sources = ["../components/ActivityLog.tsx", "../components/AccountDrawer.tsx", "../views/Forecast.tsx", "../views/Overview.tsx", "../views/Access.tsx"].map((p) =>
      read(p),
    )
    for (const s of sources) {
      // User-facing strings: JSX text and string literals (comments aside).
      const strings = [...s.replace(/\/\*[\s\S]*?\*\/|\/\/.*$/gm, "").matchAll(/"([^"\n]*)"|`([^`]*)`|>([^<>{}\n]+)</g)].map((m) => m[1] ?? m[2] ?? m[3] ?? "")
      for (const t of strings) {
        expect(t).not.toMatch(JARGON)
      }
    }
  })

  test("the data plane names the agent path in plain words", async () => {
    const { Access } = await import("../views/Access")
    render(<Access />)
    const gate = await screen.findByRole("region", { name: "Data plane" })
    expect(gate).toHaveTextContent("Where apps and agents send model requests")
    expect(gate).toHaveTextContent("/v1/* /acp")
  })
})
