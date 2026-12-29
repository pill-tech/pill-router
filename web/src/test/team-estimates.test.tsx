import { act, render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, describe, expect, test, vi } from "vitest"
import type { Account, AccountCapacity, DetailedForecast, EstimatedPool, OverviewResponse, PoolCapacitySnapshot, ProviderCapacity, Runway } from "../api/types"
import { AccountRow, EstChip, ProviderHead, TeamPools } from "../components/Capacity"
import { deriveProviderCapacity, figureEstimated, hasFigures, isUnmetered, laneSegments, leadSentence, poolOfSeat, poolQuotaKnown, shortFill, stripUnlock, weekFill } from "../lib/capacity"
import { Forecast, chartEstimated, chartPool, withEstimatedRunway } from "../views/Forecast"
import { Overview } from "../views/Overview"
import { openWallGroups, stubFetchWithDemo } from "./fetch-demo"

/** The `est.` chips inside an element. */
const ests = (el: Element) => [...el.querySelectorAll(".est")]

const NOW = Date.parse("2026-12-21T12:00:00Z")
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()

/** An estimated Workspace Team seat at 60% of its short window and 80% of its week. */
function seat(id = "ws-1", over: Partial<AccountCapacity> = {}): AccountCapacity {
  return {
    account_id: id,
    label: id,
    provider: "antigravity",
    plan_tier: "ws-gemini-teams-premium-tier",
    enabled: true,
    tier_weight: 2.5,
    calibrated: false,
    calibration_source: "nominal",
    quota_known: false,
    quota_estimated: true,
    state: "ready",
    low: false,
    binding: "family_five_hour:gemini",
    short_left_pct: 60,
    short_resets_at: inH(3),
    week_left_pct: 80,
    week_resets_at: inH(100),
    usable_now_pct: 60,
    trapped_week_pct: 20,
    unlock_at: null,
    unlock_adds_pct: 0,
    route_rank: 0,
    scoped_caps: [],
    families: [
      { family: "gemini", short_left_pct: 60, short_resets_at: inH(3), week_left_pct: 80, week_resets_at: inH(100), usable_now_pct: 60, trapped_week_pct: 20, eligible: true, ineligible_reason: null },
      { family: "claude_gpt", short_left_pct: null, short_resets_at: null, week_left_pct: null, week_resets_at: null, usable_now_pct: 0, trapped_week_pct: 0, eligible: false, ineligible_reason: "PLAN_NOT_INCLUDED" },
    ],
    exhausted_scopes: ["claude_gpt"],
    updated_at: inH(-0.1),
    ...over,
  }
}

const win = (over: Partial<NonNullable<EstimatedPool["week"]>> = {}): NonNullable<EstimatedPool["week"]> => ({
  budget_tokens: 1_000,
  used_tokens: 380,
  remaining_pct: 62,
  started_at: inH(-1),
  resets_at: inH(4),
  limited: false,
  over_budget: false,
  exhausts_at: null,
  anchor: "rolling",
  ...over,
})

const POOLS: EstimatedPool[] = [
  { domain: "example.com", profile: "std", seats: ["ws-1", "ws-2"], active_seats: 2, short_window_hours: 3, short: win({ remaining_pct: 0, limited: true, resets_at: inH(2), anchor: "lock" }), week: win({ remaining_pct: 31, resets_at: inH(30) }), burn_tokens_per_hour: 10, usd_per_mtok: 0.4 },
  { domain: "example.org", profile: "std", seats: ["ws-3"], active_seats: 1, short_window_hours: 3, short: null, week: win({ remaining_pct: 62, exhausts_at: inH(20), resets_at: inH(50) }), burn_tokens_per_hour: 10, usd_per_mtok: null },
]

describe("estimated Team quota", () => {
  test("an estimated seat draws its figures, never counted as unmetered or known", () => {
    const c = seat()
    expect(hasFigures(c)).toBe(true)
    expect(isUnmetered(c)).toBe(false)
    expect(shortFill(c)).toEqual({ solid: 60, hatched: 0 })
    expect(weekFill(c)).toEqual({ solid: 60, hatched: 20 })
    // On the Gemini lane it keeps its figures and stays an estimate.
    const segs = laneSegments([c], { provider: "antigravity", group: "gemini" })
    expect(segs).toHaveLength(1)
    expect(segs[0]!.account).toMatchObject({ quota_known: false, quota_estimated: true })
    const p = deriveProviderCapacity("antigravity", [c], undefined, "gemini")
    expect(p).toMatchObject({ quota_known: false, quota_estimated: true, estimated_accounts: 1, unmetered_accounts: 0, usable_now_pct: 60 })
    expect(poolQuotaKnown(p)).toBe(true)
    // Without an estimate the same seat is unmetered, as before.
    const bare = seat("ws-1", { quota_estimated: undefined })
    expect(hasFigures(bare)).toBe(false)
    expect(isUnmetered(bare)).toBe(true)
    expect(poolOfSeat(POOLS, "ws-3")?.domain).toBe("example.org")
    expect(poolOfSeat(POOLS, "nope")).toBeNull()
  })

  test("its row shows figures with the est. tag, not Quota not reported", () => {
    const { container } = render(<AccountRow cap={seat()} now={NOW} onOpen={() => {}} />)
    const row = container.querySelector<HTMLElement>(".arow2")!
    expect(ests(row)).toHaveLength(1)
    expect(ests(row)[0]).toHaveTextContent("est.")
    expect(row).not.toHaveTextContent("Quota not reported")
    expect(row.querySelector(".a-bars")).toHaveTextContent("80%")
    expect(row.querySelector(".a-bars")).not.toHaveTextContent("—")
  })

  test("an all-estimated Gemini lane shows its figures tagged, and its Team pools", () => {
    const cap: ProviderCapacity = { ...deriveProviderCapacity("antigravity", [seat()], undefined, "gemini") }
    const { container } = render(<ProviderHead cap={cap} accounts={[seat()]} pools={POOLS} now={NOW} />)
    const figs = container.querySelector<HTMLElement>(".phead-figs")!
    expect(figs).toHaveTextContent("60%")
    expect(figs).not.toHaveTextContent("—")
    expect(ests(figs)).toHaveLength(2)
    const rows = within(screen.getByRole("list", { name: "Team pools" })).getAllByRole("listitem")
    expect(rows).toHaveLength(2)
    // A limited window: out, back when its lock ends.
    expect(rows[0]).toHaveTextContent("example.com")
    expect(rows[0]).toHaveTextContent("2 seats")
    expect(rows[0]).toHaveTextContent(/Now\s*Out · back ~.*\d\d:\d\d/)
    expect(rows[0]).toHaveTextContent(/Week\s*31%/)
    expect(rows[0]).not.toHaveTextContent("Runs out")
    // An open window: when it runs out, and when it resets.
    expect(rows[1]).toHaveTextContent("1 seat")
    expect(rows[1]).toHaveTextContent(/Week\s*62%/)
    expect(rows[1]).toHaveTextContent(/Runs out .+ \| Resets .+/)
    expect(ests(rows[1]!)).toHaveLength(1)
  })

  test("pools are shown only under Antigravity's Gemini lane, and nothing without pools", () => {
    const third = { ...deriveProviderCapacity("antigravity", [], undefined, "claude_gpt") }
    const { container, rerender } = render(<ProviderHead cap={third} accounts={[]} pools={POOLS} now={NOW} />)
    expect(container.querySelector(".tpools")).toBeNull()
    rerender(<TeamPools pools={[]} now={NOW} />)
    expect(container.querySelector(".tpools")).toBeNull()
  })

  test("the forecast lead takes the live forecast's estimated runway, and the chart says so", () => {
    const plain: Runway = { provider: "antigravity", group: "gemini", days_runway: 2, runs_dry_at: inH(48), days_runway_with_resets: 2, runs_dry_at_with_resets: inH(48), hours_gained: 0, api_usd_saved: 0, reason: "", has_demand: true, horizon_days: 14 }
    const est: Runway = { ...plain, days_runway: 5, runs_dry_at: inH(120), estimated: true }
    const fc = { runway: [est], provider: null, group: null, estimates_applied: true } as Pick<DetailedForecast, "runway" | "provider" | "group" | "what_if" | "estimates_applied">
    expect(withEstimatedRunway([plain], fc)).toEqual([est])
    expect(withEstimatedRunway([plain], { ...fc, estimates_applied: false })).toEqual([plain])
    expect(withEstimatedRunway([plain], { ...fc, group: "gemini" })).toEqual([plain])
    expect(chartEstimated(fc, { provider: "antigravity", group: "gemini" })).toBe(true)
    expect(chartEstimated(fc, { provider: "codex" })).toBe(false)
    expect(chartEstimated(fc, null)).toBe(true)
  })

  test("EstChip: screen readers hear Estimated, sighted users see est.", () => {
    const { container } = render(<EstChip />)
    const chip = container.querySelector(".est")!
    expect(chip.tagName).toBe("SPAN")
    expect(chip.hasAttribute("aria-label")).toBe(false)
    expect(screen.getByText("Estimated")).toHaveClass("sr-only")
    expect(screen.getByText("est.")).toHaveAttribute("aria-hidden", "true")
  })

  test("an estimated seat's short bar is keyed by its pool's window", () => {
    const { container, rerender } = render(<AccountRow cap={seat()} now={NOW} onOpen={() => {}} shortHours={3} />)
    expect(container.querySelector(".a-k")).toHaveTextContent(/^3h$/)
    rerender(<AccountRow cap={seat()} now={NOW} onOpen={() => {}} />)
    expect(container.querySelector(".a-k")).toHaveTextContent(/^5h$/)
    // A measured account keeps its own 5h key.
    rerender(<AccountRow cap={seat("m", { quota_estimated: undefined, quota_known: true })} now={NOW} onOpen={() => {}} shortHours={3} />)
    expect(container.querySelector(".a-k")).toHaveTextContent(/^5h$/)
  })

  test("the headline's secondary lines and the strip unlock carry the estimate", () => {
    // ws-1's estimated short window is spent until it resets in 2 hours.
    const spent = seat("ws-1", { state: "waiting_5h", usable_now_pct: 0, short_left_pct: 0, short_resets_at: inH(2), unlock_at: inH(2), unlock_adds_pct: 80 })
    spent.families = [{ ...spent.families[0]!, short_left_pct: 0, short_resets_at: inH(2), usable_now_pct: 0, trapped_week_pct: 80, eligible: false, ineligible_reason: "EXHAUSTED:5h", estimated: true }, spent.families[1]!]
    const est = deriveProviderCapacity("antigravity", [spent, seat("ws-2")], undefined, "gemini")
    expect(est.next_unlock).toMatchObject({ account_id: "ws-1", estimated: true })
    const claude: ProviderCapacity = { ...deriveProviderCapacity("claude_code", []), provider: "claude_code", counts: { ...est.counts, enabled: 1 }, quota_known: true, usable_now_pct: 10, quota_estimated: undefined, next_unlock: null }
    const runways: Runway[] = [
      { provider: "claude_code", days_runway: 0.5, runs_dry_at: inH(12), days_runway_with_resets: 0.5, runs_dry_at_with_resets: inH(12), hours_gained: 0, api_usd_saved: 0, reason: "", has_demand: true, horizon_days: 14 },
      { provider: "antigravity", group: "gemini", days_runway: 14, runs_dry_at: null, days_runway_with_resets: 14, runs_dry_at_with_resets: null, hours_gained: 0, api_usd_saved: 0, reason: "", has_demand: true, horizon_days: 14, estimated: true },
    ]
    const snap: PoolCapacitySnapshot = { generated_at: inH(0), providers: [claude, est], accounts: [] }
    const lead = leadSentence(snap, runways, NOW)!
    expect(lead.provider.provider).toBe("claude_code")
    expect(lead.others).toEqual([expect.objectContaining({ label: "Antigravity (Gemini)", estimated: true })])
    expect(figureEstimated(claude, runways[0])).toBe(false)
    // A lane with no reading is never tagged.
    expect(figureEstimated({ ...est, quota_known: false, quota_estimated: undefined }, undefined)).toBe(false)
    expect(stripUnlock(snap, claude, NOW)).toMatchObject({ estimated: true, other: true })
  })

  describe("the ?demo=estimates QA scenario", () => {
    afterEach(() => {
      window.history.replaceState(null, "", "/")
      vi.resetModules()
    })

    async function estimatesDemo() {
      window.history.replaceState(null, "", "/?demo=estimates")
      vi.resetModules()
      return import("../api/demo")
    }

    test("?demo=estimates turns the demo on from a real URL", async () => {
      window.history.replaceState(null, "", "/?demo=estimates")
      vi.resetModules()
      const client = await import("../api/client")
      expect(client.DEMO_VALUES).toContain("estimates")
      expect(client.isDemo).toBe(true)
      window.history.replaceState(null, "", "/?demo=nope")
      vi.resetModules()
      expect((await import("../api/client")).isDemo).toBe(false)
    })

    test("three pools: weekly-limited, an open short window, and one over its estimate", async () => {
      const demo = await estimatesDemo()
      const ov = await demo.demoFetch<OverviewResponse>("GET", "/api/overview")
      const pools = ov.capacity!.estimates!
      expect(pools.map((p) => p.domain)).toEqual(["example.com", "example.org", "example.net"])
      // The example config's placeholder budgets, never measured ones.
      expect(pools.every((p) => p.profile === "team-default" && p.short?.budget_tokens === 100_000_000 && p.week?.budget_tokens === 1_000_000_000)).toBe(true)
      expect(pools.every((p) => p.short_window_hours === 5)).toBe(true)
      expect(pools[0]!.week).toMatchObject({ limited: true, remaining_pct: 0 })
      expect(pools[1]!.short).toMatchObject({ limited: false })
      expect(pools[1]!.short!.exhausts_at).not.toBeNull()
      expect(pools[2]!.short).toMatchObject({ over_budget: true, limited: false, remaining_pct: 0 })
      const seats = ov.capacity!.accounts.filter((a) => pools.some((p) => p.seats.includes(a.account_id)))
      expect(seats).toHaveLength(6)
      expect(seats.every((a) => a.quota_estimated && !a.quota_known)).toBe(true)
      expect(seats.find((a) => a.account_id === "ag-team-a1")).toMatchObject({ state: "week_spent" })
      const gem = ov.capacity!.providers.find((p) => p.group === "gemini")!
      expect(gem).toMatchObject({ quota_estimated: true, estimated_accounts: 6 })

      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts } })
      render(<Overview />)
      const region = await screen.findByRole("region", { name: "Antigravity (Gemini)" })
      const rows = within(within(region).getByRole("list", { name: "Team pools" })).getAllByRole("listitem")
      expect(rows[0]).toHaveTextContent(/Week\s*Out · back ~/)
      expect(rows[1]).toHaveTextContent("Runs out")
      expect(ests(region.querySelector<HTMLElement>(".phead-figs")!)).toHaveLength(2)
      // The secondary Antigravity (Gemini) line under the headline is tagged too.
      const also = [...document.querySelectorAll<HTMLElement>(".answer .also > span")]
      const gemLine = also.find((s) => s.textContent?.startsWith("Antigravity (Gemini)"))
      expect(gemLine, also.map((s) => s.textContent).join(" | ")).toBeTruthy()
      expect(ests(gemLine!)).toHaveLength(1)
      // Lines resting on no estimate stay plain.
      for (const s of also.filter((x) => x !== gemLine && !x.textContent?.startsWith("Antigravity (Gemini)"))) expect(ests(s)).toHaveLength(0)
      await act(async () => {})
    })

    test("the drawer of a seat over its estimate says so", async () => {
      const demo = await estimatesDemo()
      const ov = await demo.demoFetch<OverviewResponse>("GET", "/api/overview")
      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts } })
      render(<Overview />)
      await openWallGroups()
      await userEvent.setup().click((await screen.findAllByRole("button", { name: "Team example.net #1 details" }))[0]!)
      const drawer = await screen.findByRole("dialog", { name: "Team example.net #1" })
      expect(drawer).toHaveTextContent("Used more than estimated")
      expect(within(drawer).getByText(/Gemini short window/).closest(".drw-bucket")).toHaveTextContent("0% left")
      await act(async () => {})
    })

    test("an estimated next unlock in the strip is tagged", async () => {
      const demo = await estimatesDemo()
      const ov = await demo.demoFetch<OverviewResponse>("GET", "/api/overview")
      const cap = ov.capacity!
      const gem = cap.providers.find((p) => p.provider === "antigravity" && p.group === "gemini")!
      const seat = cap.accounts.find((a) => a.account_id === "ag-team-a1")!
      const at = new Date(Date.now() + 3_600_000).toISOString()
      const providers = cap.providers.map((p) =>
        p === gem ? { ...p, next_unlock: { at, account_id: seat.account_id, account_label: seat.label, kind: "week_spent" as const, adds_account_pct: 100, adds_pool_pct: 20, estimated: true } } : { ...p, next_unlock: null },
      )
      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/overview": { ...ov, capacity: { ...cap, providers } }, "GET /api/accounts": { accounts } })
      render(<Overview />)
      const lbl = await screen.findByText(/next unlock$|^Next unlock$/i, { selector: ".strip .lbl" })
      const cell = lbl.parentElement!
      expect(cell).toHaveTextContent(seat.label)
      expect(ests(cell.querySelector(".v")!)).toHaveLength(1)
      await act(async () => {})
    })

    test("the forecast flags its estimated runway and swimlanes", async () => {
      const demo = await estimatesDemo()
      const fc = await demo.demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
      expect(fc.estimates_applied).toBe(true)
      expect(fc.runway.find((r) => r.provider === "antigravity" && r.group === "gemini")?.estimated).toBe(true)
      expect(fc.swimlanes.filter((l) => l.estimated).map((l) => l.account_id)).toContain("ag-team-b1")
      const { accounts } = await demo.demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
      stubFetchWithDemo({ "GET /api/forecast": fc, "GET /api/accounts": { accounts } })
      render(<Forecast />)
      // The chart is marked exactly when the pool it charts rests on estimates.
      const marked = chartEstimated(fc, chartPool(fc))
      const slider = await screen.findByRole("slider", { name: /usable capacity over the next/ })
      expect(slider.getAttribute("aria-label")?.endsWith("(estimated)") ?? false).toBe(marked)
      if (marked) expect(ests(document.body).length).toBeGreaterThan(0)
      // The Model groups tab tags the Gemini group the estimated seats report, and only it.
      expect(fc.model_groups.find((g) => g.provider === "antigravity" && g.group === "gemini")?.estimated).toBe(true)
      await userEvent.setup().click(screen.getByRole("tab", { name: "Model groups" }))
      const gemini = await screen.findByRole("button", { name: /^Chart Gemini on / })
      expect(ests(gemini)).toHaveLength(1)
      for (const b of screen.getAllByRole("button", { name: /^Chart / })) if (b !== gemini) expect(ests(b)).toHaveLength(0)
      await act(async () => {})
    })
  })
})
