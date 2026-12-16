import { act, render, screen, within } from "@testing-library/react"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, DetailedForecast, OverviewResponse, ProviderCapacity, QuotaBucket, Runway } from "../api/types"
import { AccountRow } from "../components/Capacity"
import {
  deriveAccountCapacity,
  deriveSnapshot,
  inProviderLane,
  laneAccountView,
  laneSegments,
  leadSentence,
  parseProviderKey,
  providerDomId,
  providerKey,
  providerLabel,
  scopeDivergence,
} from "../lib/capacity"
import { laneName, skipReason } from "../lib/format"
import { Accounts } from "../views/Accounts"
import { Forecast, chartPoints, chartPool, chartSwimlanes, forecastPath, groupsFor, inChartPool, providerChoices } from "../views/Forecast"
import { Overview } from "../views/Overview"
import { showList, stubFetchWithDemo } from "./fetch-demo"

afterEach(() => vi.unstubAllGlobals())

const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h: number, extra: Partial<QuotaBucket> = {}): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null, ...extra })

function acct(over: Partial<Account>): Account {
  return {
    id: "a",
    provider: "antigravity",
    label: "A",
    plan_tier: "g1-ultra-tier",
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
    buckets: [],
    lock: null,
    active_sessions: 0,
    grants: [],
    ...over,
  }
}

/** A personal Ultra plan: Gemini's week gone, Claude + GPT untouched. */
const ultra = acct({
  id: "ultra",
  label: "Personal Ultra",
  buckets: [
    bucket("family_five_hour:gemini", 0, 2),
    bucket("family_seven_day:gemini", 100, 30),
    bucket("family_five_hour:claude_gpt", 0, 3),
    bucket("family_seven_day:claude_gpt", 0, 100),
  ],
})

/** A Workspace plan: Google reports no Gemini quota, and the plan has no third-party models. */
const ws = acct({ id: "ws", label: "Team Workspace", plan_tier: "ws-gemini-teams-premium-tier" })
/** The same, carrying the router's plan-not-included marker. */
const wsMarked = acct({
  id: "ws2",
  label: "Team Marked",
  plan_tier: "ws-gemini-teams-premium-tier",
  buckets: [bucket("family_seven_day:claude_gpt", 0, 100, { eligible: false, ineligible_reason: "PLAN_NOT_INCLUDED" })],
})

const GEMINI = { provider: "antigravity" as const, group: "gemini" }
const THIRD = { provider: "antigravity" as const, group: "claude_gpt" }

describe("lane keys and names", () => {
  test("a lane is keyed and named on its own", () => {
    expect(providerKey({ provider: "claude_code" })).toBe("claude_code")
    expect(providerKey(GEMINI)).toBe("antigravity:gemini")
    expect(providerKey(THIRD)).toBe("antigravity:claude_gpt")
    expect(providerDomId(GEMINI)).toBe("prov-antigravity-gemini")
    expect(providerDomId(THIRD)).toBe("prov-antigravity-claude_gpt")
    expect(providerDomId({ provider: "codex" })).toBe("prov-codex")
    expect(parseProviderKey("antigravity:claude_gpt")).toEqual({ provider: "antigravity", group: "claude_gpt" })
    expect(parseProviderKey("codex")).toEqual({ provider: "codex", group: null })
    expect(laneName("antigravity", "gemini")).toBe("Antigravity (Gemini)")
    expect(laneName("antigravity", "claude_gpt")).toBe("Antigravity (Third-party models)")
    expect(providerLabel({ provider: "antigravity", group: "claude_gpt", active_group: "claude_gpt" })).toBe("Antigravity (Third-party models)")
    // Older routers: one Antigravity pool named after the group carrying its demand.
    expect(providerLabel({ provider: "antigravity", active_group: "claude_gpt" })).toBe("Antigravity (Third-party models)")
    expect(providerLabel({ provider: "claude_code" }, true)).toBe("Claude Code")
  })

  test("a plan without the model reads in plain words", () => {
    expect(skipReason("PLAN_NOT_INCLUDED")).toBe("Model not on this plan")
  })
})

describe("lane membership and the lane view", () => {
  const u = deriveAccountCapacity(ultra, NOW)
  const w = deriveAccountCapacity(ws, NOW)
  const wm = deriveAccountCapacity(wsMarked, NOW)

  test("every Antigravity account is in the Gemini lane; Workspace plans are never in the third-party lane", () => {
    for (const c of [u, w, wm]) expect(inProviderLane(c, GEMINI)).toBe(true)
    expect(inProviderLane(u, THIRD)).toBe(true)
    expect(inProviderLane(w, THIRD)).toBe(false)
    expect(inProviderLane(wm, THIRD)).toBe(false)
    // A polled account with no claude_gpt quota is out; one never polled is in.
    const geminiOnly = deriveAccountCapacity(acct({ id: "g", buckets: [bucket("family_seven_day:gemini", 10, 50)] }), NOW)
    expect(inProviderLane(geminiOnly, THIRD)).toBe(false)
    const unpolled = deriveAccountCapacity(acct({ id: "n", last_checked_at: null }), NOW)
    expect(inProviderLane(unpolled, THIRD)).toBe(true)
    // Other providers are one pool.
    expect(inProviderLane({ ...u, provider: "codex" }, { provider: "codex" })).toBe(true)
    expect(inProviderLane(u, { provider: "codex" })).toBe(false)
  })

  test("an Ultra with no Gemini left reads 0% and week spent under Gemini, never half", () => {
    expect(u.usable_now_pct).toBe(50)
    const g = laneAccountView(u, "gemini")
    expect(g).toMatchObject({ quota_known: true, state: "week_spent", usable_now_pct: 0, week_left_pct: 0, unlock_at: inH(30), exhausted_scopes: ["gemini"] })
    expect(g.families.map((f) => f.family)).toEqual(["gemini"])
    expect(scopeDivergence(g) ?? "").not.toMatch(/Claude|GPT/)
    const t = laneAccountView(u, "claude_gpt")
    expect(t).toMatchObject({ quota_known: true, state: "ready", usable_now_pct: 100, week_left_pct: 100, unlock_at: null, exhausted_scopes: [] })
    expect(scopeDivergence(t)).toBeNull()
  })

  test("a Workspace account is unmetered under Gemini: no quota known, ready", () => {
    expect(wm).toMatchObject({ quota_known: false, state: "ready", usable_now_pct: 0, trapped_week_pct: 0, exhausted_scopes: ["claude_gpt"] })
    expect(wm.families).toEqual([expect.objectContaining({ family: "claude_gpt", eligible: false, ineligible_reason: "PLAN_NOT_INCLUDED" })])
    for (const c of [w, wm]) {
      const g = laneAccountView(c, "gemini")
      expect(g).toMatchObject({ quota_known: false, state: "ready", usable_now_pct: 0, week_left_pct: null, trapped_week_pct: 0, families: [] })
    }
    // Locked, it keeps its lock and its return time.
    const locked = deriveAccountCapacity({ ...ws, lock: { kind: "transient", rejected_at: inH(-0.1), until: inH(1), reason: "cooling down" } }, NOW)
    expect(laneAccountView(locked, "gemini")).toMatchObject({ quota_known: false, state: "locked", unlock_at: inH(1) })
  })

  test("the lane strip draws only accounts with quota for the lane", () => {
    const caps = [u, w]
    expect(laneSegments(caps, GEMINI).map((s) => s.account.account_id)).toEqual(["ultra"])
    expect(laneSegments(caps, THIRD).map((s) => s.account.account_id)).toEqual(["ultra"])
    expect(laneSegments(caps, GEMINI)[0]!.week.solid).toBe(0)
  })

  test("an unmetered Workspace row says its quota is not reported, never not checked", () => {
    const g = laneAccountView(deriveAccountCapacity(ws, NOW), "gemini")
    const { container } = render(<AccountRow cap={g} account={ws} now={NOW} onOpen={() => {}} />)
    expect(container.querySelector(".a-v")).toHaveTextContent("—")
    expect(container).toHaveTextContent("Ready")
    expect(container).toHaveTextContent("Quota not reported")
    expect(container).not.toHaveTextContent("Not checked yet")
  })

  test("a Workspace account Google meters per model shows real Gemini usage and reset, third-party still excluded", () => {
    const metered = acct({
      id: "wsm",
      label: "Team Metered",
      plan_tier: "ws-gemini-teams-premium-tier",
      buckets: [
        bucket("family_seven_day:gemini", 30, 20),
        bucket("family_seven_day:claude_gpt", 100, 0, { resets_at: null, eligible: false, ineligible_reason: "PLAN_NOT_INCLUDED" }),
      ],
    })
    const cap = deriveAccountCapacity(metered, NOW)
    expect(inProviderLane(cap, THIRD)).toBe(false)
    const g = laneAccountView(cap, "gemini")
    expect(g).toMatchObject({ quota_known: true, state: "ready", week_left_pct: 70 })
    const { container } = render(<AccountRow cap={g} account={metered} now={NOW} onOpen={() => {}} />)
    expect(container).not.toHaveTextContent("Quota not reported")
    expect(container).toHaveTextContent("70%")
  })
})

describe("the client snapshot splits Antigravity", () => {
  test("two lanes, each pooled over its metered accounts", () => {
    const snap = deriveSnapshot([ultra, ws], [], NOW)
    expect(snap.providers.map(providerKey)).toEqual(["antigravity:gemini", "antigravity:claude_gpt"])
    const [g, t] = snap.providers as [ProviderCapacity, ProviderCapacity]
    // The Workspace account neither inflates nor dilutes Gemini: only the Ultra is metered there.
    expect(g).toMatchObject({ group: "gemini", usable_now_pct: 0, week_left_pct: 0, unmetered_accounts: 1, quota_known: true, total_weight: 10 })
    expect(g.counts.total).toBe(2)
    expect(g.next_unlock).toMatchObject({ account_id: "ultra", at: inH(30) })
    expect(t).toMatchObject({ group: "claude_gpt", usable_now_pct: 100, unmetered_accounts: 0, quota_known: true })
    expect(t.counts.total).toBe(1)
  })

  test("a Workspace-only fleet has a Gemini lane with no quota known, no third-party lane, and no 0% alarm", () => {
    const snap = deriveSnapshot([ws], [], NOW)
    expect(snap.providers.map(providerKey)).toEqual(["antigravity:gemini"])
    expect(snap.providers[0]).toMatchObject({ quota_known: false, unmetered_accounts: 1 })
    const lead = leadSentence(snap, [], NOW)!
    expect(lead.hit).toBe("—")
    expect(`${lead.hit} ${lead.rest}`).not.toMatch(/0%/)
  })

  test("a lane's runway is matched by provider and lane", () => {
    const rw = (group: string, days: number): Runway => ({
      provider: "antigravity",
      group,
      days_runway: days,
      runs_dry_at: inH(days * 24),
      days_runway_with_resets: days,
      runs_dry_at_with_resets: inH(days * 24),
      hours_gained: 0,
      api_usd_saved: 0,
      reason: "",
      has_demand: true,
      horizon_days: 14,
    })
    const runway = [rw("gemini", 1), rw("claude_gpt", 3)]
    const snap = deriveSnapshot([ultra], runway, NOW)
    expect(snap.providers.map((p) => p.days_runway)).toEqual([1, 3])
  })
})

describe("views", () => {
  async function stubLanes() {
    const demo = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const accounts = [ultra, ws]
    const ov: OverviewResponse = { summary: { ...demo.summary, attention: [] }, accounts, capacity: deriveSnapshot(accounts, [], NOW), next_up: [] }
    stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts }, "GET /api/providers": { providers: [] } })
  }

  const uniqueIds = () => {
    const ids = [...document.querySelectorAll("[id]")].map((e) => e.id)
    expect(new Set(ids).size).toBe(ids.length)
  }

  test("Overview shows each Antigravity lane as its own provider", async () => {
    await stubLanes()
    render(<Overview />)
    const lead = await screen.findByRole("heading", { level: 2, name: /^0% Antigravity \(Gemini\) usable/ })
    expect(lead).not.toHaveTextContent("50%")
    const gemini = screen.getByRole("region", { name: "Antigravity (Gemini)" })
    const third = screen.getByRole("region", { name: "Antigravity (Third-party models)" })
    expect(document.getElementById("prov-antigravity-gemini")).not.toBeNull()
    expect(document.getElementById("prov-antigravity-claude_gpt")).not.toBeNull()
    uniqueIds()
    expect(within(gemini).getByText(/1 unmetered/)).toBeInTheDocument()
    await showList("Antigravity (Gemini)")
    const row = (block: HTMLElement, id: string) => block.querySelector<HTMLElement>(`.arow2[data-account="${id}"]`)
    expect(row(gemini, "ws")).toHaveTextContent("Quota not reported")
    expect(row(gemini, "ws")).toHaveTextContent("Ready")
    expect(row(gemini, "ultra")).toHaveTextContent("Week spent")
    expect(row(gemini, "ultra")).toHaveTextContent(/back \S/)
    expect(row(gemini, "ultra")).not.toHaveTextContent(/Claude|GPT/)
    await showList("Antigravity (Third-party models)")
    expect(row(third, "ws")).toBeNull()
    expect(row(third, "ultra")).toHaveTextContent("Ready")
    expect(row(third, "ultra")).not.toHaveTextContent(/Gemini/)
    await act(async () => {})
  })

  test("Accounts lists both lanes, Workspace only under Gemini, with one Add account", async () => {
    await stubLanes()
    render(<Accounts />)
    const gemini = await screen.findByRole("region", { name: "Antigravity (Gemini)" })
    const third = screen.getByRole("region", { name: "Antigravity (Third-party models)" })
    expect(screen.getAllByRole("button", { name: "Add account" })).toHaveLength(1)
    await showList("Antigravity (Gemini)")
    await showList("Antigravity (Third-party models)")
    expect(gemini.querySelector('.arow2[data-account="ws"]')).toHaveTextContent("Quota not reported")
    expect(third.querySelector('.arow2[data-account="ws"]')).toBeNull()
    expect(third.querySelectorAll(".arow2")).toHaveLength(1)
    uniqueIds()
    await act(async () => {})
  })

  test("a lane whose every account is unmetered shows no figures and raises no 0% alarm", async () => {
    const demo = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const accounts = [ws, wsMarked]
    const capacity = deriveSnapshot(accounts, [], NOW)
    expect(capacity.providers.map(providerKey)).toEqual(["antigravity:gemini"])
    expect(capacity.providers[0]).toMatchObject({ quota_known: false, unmetered_accounts: 2 })
    const ov: OverviewResponse = { summary: { ...demo.summary, attention: [] }, accounts, capacity, next_up: [] }
    stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts }, "GET /api/providers": { providers: [] } })
    render(<Overview />)
    const gemini = await screen.findByRole("region", { name: "Antigravity (Gemini)" })
    const lead = document.querySelector<HTMLElement>("h2.lead")!
    expect(lead.querySelector(".hit")).toHaveTextContent(/^—$/)
    expect(lead).not.toHaveTextContent(/\d%/)
    expect(screen.queryByRole("region", { name: "Antigravity (Third-party models)" })).toBeNull()
    expect(within(gemini).getByText(/2 unmetered/)).toBeInTheDocument()
    const figs = gemini.querySelector(".phead-figs")!
    expect(within(figs as HTMLElement).getAllByText("—").length).toBeGreaterThanOrEqual(2)
    expect(figs).not.toHaveTextContent(/\d%/)
    await showList("Antigravity (Gemini)")
    for (const id of ["ws", "ws2"]) {
      const row = gemini.querySelector<HTMLElement>(`.arow2[data-account="${id}"]`)
      expect(row).toHaveTextContent("Quota not reported")
      expect(row).toHaveTextContent("Ready")
    }
    await act(async () => {})
  })
})

describe("Forecast lanes", () => {
  test("the provider picker lists both Antigravity lanes as providers", () => {
    const caps = [ultra, ws].map((a) => deriveAccountCapacity(a, NOW))
    expect(providerChoices([ultra, ws], caps)).toEqual([
      { value: "all", label: "All providers" },
      { value: "antigravity:gemini", label: "Antigravity (Gemini)" },
      { value: "antigravity:claude_gpt", label: "Antigravity (Third-party models)" },
    ])
    // A Workspace-only fleet has no third-party lane to pick.
    expect(providerChoices([ws], caps.slice(1)).map((x) => x.value)).toEqual(["all", "antigravity:gemini"])
  })

  test("a lane is requested by name, and a model group within it as provider and group", () => {
    expect(forecastPath("168", "antigravity:gemini", "all")).toBe("/api/forecast?horizon_hours=168&provider=antigravity%3Agemini")
    expect(forecastPath("168", "antigravity:gemini", "gemini_argon")).toBe("/api/forecast?horizon_hours=168&provider=antigravity&group=gemini_argon")
    const g = (group: string) => ({ provider: "antigravity" as const, group, accounts: 1, ready_accounts: 1, exhausted_accounts: 0, usable_now_pct: 1, week_left_pct: 1, next_reset_at: null })
    const cat = [g("gemini"), g("gemini_argon"), g("claude_gpt")]
    expect(groupsFor(cat, "antigravity:gemini")).toEqual(["gemini", "gemini_argon"])
    expect(groupsFor(cat, "antigravity:claude_gpt")).toEqual(["claude_gpt"])
  })

  test("with every provider, a lane is charted on its own series, never the blended one", async () => {
    const fc = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=24")
    expect(Object.keys(fc.lane_series ?? {}).sort()).toEqual(["antigravity:claude_gpt", "antigravity:gemini"])
    // Each Antigravity account once per lane it is in; the Workspace account never in the third-party lane.
    const ag = fc.swimlanes.filter((l) => l.provider === "antigravity")
    expect(ag.every((l) => l.group === "gemini" || l.group === "claude_gpt")).toBe(true)
    expect(ag.some((l) => l.account_id === "ag-team-1" && l.group === "claude_gpt")).toBe(false)
    const only = { ...fc, runway: fc.runway.filter((r) => r.provider === "antigravity") }
    const pool = chartPool(only)
    expect(pool?.provider).toBe("antigravity")
    expect(pool?.group === "gemini" || pool?.group === "claude_gpt").toBe(true)
    expect(chartPoints(only, pool)).toBe(fc.lane_series![providerKey(pool!)])
  })

  test("the router's lane request reads as that lane", async () => {
    const fc = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=24&provider=antigravity:claude_gpt")
    expect(fc).toMatchObject({ provider: "antigravity", group: "claude_gpt" })
    expect(fc.runway.map((r) => r.group)).toEqual(["claude_gpt"])
    expect(fc.swimlanes.map((l) => l.account_id)).not.toContain("ag-team-1")
    expect(chartPool(fc)).toEqual({ provider: "antigravity", group: "claude_gpt" })
  })

  /** The demo forecast with Antigravity (Gemini) ahead of every other pool in the runway. */
  async function geminiLeads() {
    const fc = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    const isGemini = (r: Runway) => r.provider === "antigravity" && r.group === "gemini"
    const lead = { ...fc.runway.find(isGemini)!, days_runway: 0.2, runs_dry_at: inH(5), days_runway_with_resets: 0.2, runs_dry_at_with_resets: inH(5), has_demand: true }
    return { ...fc, runway: [...fc.runway.filter((r) => !isGemini(r)).map((r) => ({ ...r, days_runway: Math.max(r.days_runway, 3), days_runway_with_resets: Math.max(r.days_runway_with_resets, 3) })), lead] }
  }

  test("with every provider and the Gemini lane leading, the chart draws only that lane", async () => {
    const fc = await geminiLeads()
    const pool = chartPool(fc)
    expect(pool).toEqual({ provider: "antigravity", group: "gemini" })
    // The lane's own series, never the blended Antigravity one.
    const points = chartPoints(fc, pool)
    expect(points).toBe(fc.lane_series!["antigravity:gemini"])
    expect(points).not.toBe(fc.series.antigravity)
    expect(points.length).toBeGreaterThan(0)
    // Only that lane's swimlanes: no other provider, no third-party swimlane, the Workspace account included.
    const lanes = chartSwimlanes(fc.swimlanes, pool)
    expect(lanes.length).toBeGreaterThan(0)
    expect(lanes.every((l) => l.provider === "antigravity" && l.group === "gemini")).toBe(true)
    expect(lanes).toHaveLength(fc.swimlanes.filter((l) => l.provider === "antigravity" && l.group === "gemini").length)
    expect(lanes.some((l) => l.account_id === "ag-team-1")).toBe(true)
    // Unlocks follow the lane too.
    expect(inChartPool(pool, "antigravity", "gemini_argon")).toBe(true)
    expect(inChartPool(pool, "antigravity", "claude_gpt")).toBe(false)
    expect(inChartPool(pool, "claude_code", null)).toBe(false)
  })

  test("the Forecast view charts the leading Gemini lane by default", async () => {
    const fc = await geminiLeads()
    stubFetchWithDemo({ "GET /api/forecast": fc })
    render(<Forecast />)
    expect(await screen.findByRole("slider", { name: /^Antigravity \(Gemini\) usable capacity over the next/ })).toBeInTheDocument()
    const n = fc.swimlanes.filter((l) => l.provider === "antigravity" && l.group === "gemini").length
    expect(screen.getByRole("img", { name: `${n} accounts over the next 168 hours` })).toBeInTheDocument()
    await act(async () => {})
  })

  test("demo summary models drop a plan-excluded Workspace account from a Claude model only", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const model = (id: string) => ov.summary.models.find((m) => m.model === id)!
    const unmetered = ov.capacity!.accounts.filter(
      (a) => a.provider === "antigravity" && a.enabled && !a.quota_known && !!a.updated_at && a.state !== "needs_signin",
    )
    expect(model("claude-opus-5-5")).toMatchObject({ unmetered_accounts: 0, quota_known: true })
    expect(model("gemini-4-neon")).toMatchObject({ unmetered_accounts: unmetered.length, quota_known: true })
  })

  describe("the ?demo=workspace QA scenario", () => {
    afterEach(() => {
      window.history.replaceState(null, "", "/")
      vi.resetModules()
    })

    /** The demo module as loaded under `?demo=workspace`. */
    async function workspaceDemo() {
      window.history.replaceState(null, "", "/?demo=workspace")
      vi.resetModules()
      const demo = await import("../api/demo")
      const client = await import("../api/client")
      expect(client.isDemo).toBe(true)
      return demo
    }

    test("the Gemini lane is all unmetered: no third-party lane, no figures, no 0% alarm", async () => {
      const demo = await workspaceDemo()
      const ov = await demo.demoFetch<OverviewResponse>("GET", "/api/overview")
      const ag = ov.capacity!.providers.filter((p) => p.provider === "antigravity")
      expect(ag.map(providerKey)).toEqual(["antigravity:gemini"])
      expect(ag[0]).toMatchObject({ quota_known: false })
      expect(ag[0]!.unmetered_accounts).toBeGreaterThan(0)
      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts } })
      render(<Overview />)
      const gemini = await screen.findByRole("region", { name: "Antigravity (Gemini)" })
      expect(screen.queryByRole("region", { name: "Antigravity (Third-party models)" })).toBeNull()
      const figs = gemini.querySelector<HTMLElement>(".phead-figs")!
      expect(within(figs).getAllByText("—").length).toBeGreaterThanOrEqual(2)
      expect(figs).not.toHaveTextContent(/\d%/)
      await act(async () => {})
    })

    test("summary models follow the lane rule: no unmetered capacity behind Claude, an unmetered Gemini pool", async () => {
      const demo = await workspaceDemo()
      const ov = await demo.demoFetch<OverviewResponse>("GET", "/api/overview")
      const model = (id: string) => ov.summary.models.find((m) => m.model === id)!
      // Claude: every Antigravity account is plan-excluded, so the Claude Code members alone are the pool.
      expect(model("claude-opus-5-5")).toMatchObject({ unmetered_accounts: 0, quota_known: true })
      // Gemini: only unmetered Workspace accounts, so the pooled share is no reading.
      const gemini = model("gemini-4-neon")
      expect(gemini).toMatchObject({ pooled_remaining_pct: 0, quota_known: false })
      const polled = ov.capacity!.accounts.filter((a) => a.provider === "antigravity" && a.enabled && !!a.updated_at && a.state !== "needs_signin")
      expect(polled.length).toBeGreaterThan(0)
      expect(gemini.unmetered_accounts).toBe(polled.length)
    })

    test("Antigravity (Gemini) leads the forecast, and the default chart shows that lane only", async () => {
      const demo = await workspaceDemo()
      const fc = await demo.demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
      const pool = chartPool(fc)
      expect(pool).toEqual({ provider: "antigravity", group: "gemini" })
      expect(chartPoints(fc, pool)).toBe(fc.lane_series!["antigravity:gemini"])
      const lanes = chartSwimlanes(fc.swimlanes, pool)
      expect(lanes.length).toBeGreaterThan(0)
      expect(lanes.every((l) => l.provider === "antigravity" && l.group === "gemini")).toBe(true)
      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/forecast": fc, "GET /api/accounts": { accounts } })
      render(<Forecast />)
      expect(await screen.findByRole("slider", { name: /^Antigravity \(Gemini\) usable capacity over the next/ })).toBeInTheDocument()
      expect(screen.getByRole("img", { name: `${lanes.length} accounts over the next 168 hours` })).toBeInTheDocument()
      await act(async () => {})
    })
  })
})
