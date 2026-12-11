import { act, render, screen, within } from "@testing-library/react"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { OverviewResponse, ResetsResponse, Runway } from "../api/types"
import { runwayLabel, runwayState, sortRunway } from "../lib/runway"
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

describe("Overview runway", () => {
  test("leads with the provider that runs dry and labels the rest honestly", async () => {
    await withRunway([idle, covering, depleting])
    render(<Overview />)
    const lead = await screen.findByRole("heading", { level: 2, name: /3\.8 days/ })
    expect(lead).toHaveTextContent("3.8 days of Codex left")
    const also = lead.parentElement!.querySelector<HTMLElement>(".also")!
    const others = within(also).getAllByText(/./, { selector: "span" }).map((s) => s.textContent)
    expect(others).toEqual(["Claude 14+ days", "Antigravity —"])
    expect(screen.queryByText(/14\.0 days/)).toBeNull()
    await act(async () => {})
  })

  test("a horizon-covered lead has no countdown", async () => {
    await withRunway([covering, idle])
    render(<Overview />)
    const lead = await screen.findByRole("heading", { level: 2, name: /14\+ days/ })
    expect(lead).toHaveTextContent("14+ days of Claude")
    expect(lead).not.toHaveTextContent("left")
    await act(async () => {})
  })

  test("no usage anywhere says so instead of 14.0 days", async () => {
    await withRunway([idle, rw({ provider: "codex", has_demand: false })])
    render(<Overview />)
    expect(await screen.findByRole("heading", { level: 2, name: "No usage yet" })).toBeInTheDocument()
    expect(screen.queryByText(/14\.0 days/)).toBeNull()
    await act(async () => {})
  })
})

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
