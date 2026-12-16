import { act, render, screen, within } from "@testing-library/react"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { OverviewResponse, Provider, ProviderCapacity, ResetsResponse, Runway } from "../api/types"
import { leadSentence, providerLabel } from "../lib/capacity"
import { runwayDaysLabel, runwayLabel, runwayState, sortRunway } from "../lib/runway"
import { Overview } from "../views/Overview"
import { Resets } from "../views/Resets"
import { stubFetchWithDemo } from "./fetch-demo"

afterEach(() => vi.unstubAllGlobals())

const DRY = "2030-01-04T00:00:00Z"

function rw(over: Partial<Runway>): Runway {
  return {
    provider: "claude_code",
    days_runway: 14,
    runs_dry_at: null,
    days_runway_with_resets: 14,
    runs_dry_at_with_resets: null,
    hours_gained: 0,
    api_usd_saved: 0,
    reason: "",
    has_demand: true,
    horizon_days: 14,
    ...over,
  }
}

const depleting = rw({ provider: "codex", days_runway: 3.8, runs_dry_at: DRY, days_runway_with_resets: 3.8, runs_dry_at_with_resets: DRY })
const covering = rw({ provider: "claude_code" })
const idle = rw({ provider: "antigravity", has_demand: false })

async function withRunway(runway: Runway[]) {
  const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
  const rs = await demoFetch<ResetsResponse>("GET", "/api/resets")
  stubFetchWithDemo({
    "GET /api/overview": { ...ov, summary: { ...ov.summary, runway } },
    "GET /api/resets": { ...rs, plan: { ...rs.plan, runway } },
  })
}

describe("runway wording", () => {
  test("runs dry, covers the horizon, or has no usage", () => {
    expect(runwayState(depleting)).toBe("depletes")
    expect(runwayLabel(depleting)).toBe("3.8 days")
    expect(runwayState(covering)).toBe("covers")
    expect(runwayLabel(covering)).toBe("14+ days")
    expect(runwayState(idle)).toBe("idle")
    expect(runwayLabel(idle)).toBeNull()
  })

  test("a runway under a day reads in hours, like the router", () => {
    expect(runwayDaysLabel(0)).toBe("< 1h")
    expect(runwayDaysLabel(0.01)).toBe("< 1h")
    expect(runwayDaysLabel(3 / 24)).toBe("3h")
    expect(runwayDaysLabel(5 / 24)).toBe("5h")
    expect(runwayDaysLabel(22 / 24)).toBe("22h")
    expect(runwayDaysLabel(23.8 / 24)).toBe("1.0 days")
    expect(runwayDaysLabel(1)).toBe("1.0 days")
    expect(runwayDaysLabel(3.8)).toBe("3.8 days")
    expect(runwayLabel(rw({ days_runway: 0.1, runs_dry_at: DRY }))).toBe("2h")
    expect(runwayLabel(rw({ days_runway: 0.2, runs_dry_at: DRY }))).toBe("5h")
  })

  test("resets can turn a dry runway into a covered one", () => {
    const rescued = rw({ days_runway: 2, runs_dry_at: DRY, hours_gained: 300 })
    expect(runwayLabel(rescued)).toBe("2.0 days")
    expect(runwayLabel(rescued, true)).toBe("14+ days")
  })

  test("older routers without the new fields never read as an exact 14.0 countdown", () => {
    const old = rw({})
    delete old.has_demand
    delete old.horizon_days
    expect(runwayLabel(old)).toBe("14+ days")
  })

  test("depleting first (soonest first), then covered, then no usage", () => {
    const sooner = rw({ provider: "muse", days_runway: 1.2, runs_dry_at: DRY })
    expect(sortRunway([idle, covering, depleting, sooner]).map((r) => r.provider)).toEqual(["muse", "codex", "claude_code", "antigravity"])
  })
})

describe("Overview lead", () => {
  test("a provider with nothing usable leads with 0% until it unlocks, never an average", async () => {
    await withRunway([idle, covering, depleting])
    render(<Overview />)
    const lead = await screen.findByRole("heading", { level: 2, name: /^0% Codex usable until/ })
    expect(lead.querySelector(".hit")).toHaveTextContent("0%")
    const also = lead.parentElement!.querySelector<HTMLElement>(".also")!
    expect(within(also).getByText(/^Claude/)).toBeInTheDocument()
    expect(screen.queryByText(/14\.0 days/)).toBeNull()
    await act(async () => {})
  })

  test("with everything usable, the provider that runs dry first leads with its runway", () => {
    const snap = {
      generated_at: "2030-01-01T00:00:00Z",
      accounts: [],
      providers: [cap("claude_code", 62), cap("codex", 40)],
    }
    const lead = leadSentence(snap, [covering, depleting], Date.parse("2030-01-01T00:00:00Z"))!
    expect(lead.hit).toBe("40%")
    expect(lead.rest).toBe("of Codex usable now, 3.8 days left")
    expect(lead.others).toEqual([{ provider: "claude_code", label: "Claude", text: "62% · 14+ days" }])
  })

  test("a provider whose demand sits on one model group is named with it, and a sub-day runway reads in hours", () => {
    const ag = { ...cap("antigravity", 5), active_group: "gemini" }
    const snap = { generated_at: "2030-01-01T00:00:00Z", accounts: [], providers: [cap("claude_code", 62), ag] }
    const dry = rw({ provider: "antigravity", days_runway: 3 / 24, runs_dry_at: DRY, days_runway_with_resets: 3 / 24, runs_dry_at_with_resets: DRY })
    const lead = leadSentence(snap, [covering, dry], Date.parse("2030-01-01T00:00:00Z"))!
    expect(lead.hit).toBe("5%")
    expect(lead.rest).toBe("of Antigravity (Gemini) usable now, 3h left")
    expect(lead.others).toEqual([{ provider: "claude_code", label: "Claude", text: "62% · 14+ days" }])
    // Behind another provider's headline, it keeps its group in the secondary list.
    const behind = leadSentence({ ...snap, providers: [{ ...cap("codex", 40) }, { ...ag, usable_now_pct: 70 }] }, [depleting], 0)!
    expect(behind.others).toEqual([{ provider: "antigravity", label: "Antigravity (Gemini)", text: "70%" }])
    expect(providerLabel(cap("antigravity", 5))).toBe("Antigravity")
    expect(providerLabel({ provider: "antigravity", active_group: "claude_gpt" })).toBe("Antigravity (Third-party models)")
  })

  test("the overview strip names the active group beside usable now", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const providers = ov.capacity!.providers.map((p) => (p.provider === "antigravity" ? { ...p, usable_now_pct: 0, total_weight: 1e6, active_group: "gemini" } : p))
    stubFetchWithDemo({ "GET /api/overview": { ...ov, capacity: { ...ov.capacity!, providers } }, "GET /api/providers": { providers: [] } })
    render(<Overview />)
    // The biggest pool with nothing usable leads the headline and the strip.
    await screen.findByRole("heading", { level: 2, name: /Antigravity \(Gemini\) usable/ })
    expect(screen.getByText("Antigravity (Gemini) usable now")).toBeInTheDocument()
    await act(async () => {})
  })

  test("no usage anywhere never reads as a 14.0 day countdown", () => {
    const snap = { generated_at: "2030-01-01T00:00:00Z", accounts: [], providers: [cap("claude_code", 80)] }
    const lead = leadSentence(snap, [idle, rw({ provider: "claude_code", has_demand: false })], 0)!
    expect(lead.rest).toBe("of Claude usable now, no recent usage")
    expect(`${lead.hit} ${lead.rest}`).not.toMatch(/14\.0/)
  })
})

function cap(provider: Provider, usable: number): ProviderCapacity {
  return {
    provider,
    total_weight: 1,
    usable_now_pct: usable,
    week_left_pct: usable,
    trapped_week_pct: 0,
    counts: { total: 1, enabled: 1, ready: 1, low: 0, waiting_5h: 0, week_spent: 0, group_spent: 0, locked: 0, needs_signin: 0, disabled: 0 },
    next_unlock: null,
    calibrated: true,
    calibration_source: "measured",
    dry_at: null,
    dry_at_with_resets: null,
    days_runway: null,
    days_runway_with_resets: null,
    has_demand: true,
    model_groups: [],
  }
}

describe("Resets runway", () => {
  test("leads with the depleting provider", async () => {
    await withRunway([covering, idle, depleting])
    render(<Resets />)
    const lead = await screen.findByRole("heading", { level: 2, name: /3\.8 days/ })
    expect(lead).toHaveTextContent("3.8 days of Codex left")
    await act(async () => {})
  })

  test("horizon-covered and no-usage leads", async () => {
    await withRunway([covering])
    const { unmount } = render(<Resets />)
    const lead = await screen.findByRole("heading", { level: 2, name: /14\+ days/ })
    expect(lead).not.toHaveTextContent("left")
    unmount()
    vi.unstubAllGlobals()
    await withRunway([idle])
    render(<Resets />)
    expect(await screen.findByRole("heading", { level: 2, name: "No usage yet" })).toBeInTheDocument()
    await act(async () => {})
  })
})
