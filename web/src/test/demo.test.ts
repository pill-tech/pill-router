import { describe, expect, test } from "vitest"
import { demoFetch } from "../api/demo"
import type { OverviewResponse, ResetsResponse, UsageResponse } from "../api/types"
import { pooledBuckets } from "../views/Overview"

describe("demo data adds up", () => {
  test("pooled Claude buckets match the account rows", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const claude = ov.accounts.filter((a) => a.provider === "claude_code")
    expect(claude).toHaveLength(5)
    const pooled = Object.fromEntries(pooledBuckets(claude).map((b) => [b.key, Math.round(b.remaining)]))
    expect(pooled["five_hour"]).toBe(58)
    expect(pooled["seven_day"]).toBe(39)
    expect(pooled["scoped_weekly:fable"]).toBe(22)
    expect(ov.accounts).toHaveLength(10)
  })

  test("runway and cache hit match the headline", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const claude = ov.summary.runway.find((r) => r.provider === "claude_code")!
    expect(claude.days_runway.toFixed(1)).toBe("3.8")
    expect(claude.days_runway_with_resets.toFixed(1)).toBe("4.6")
    expect(Math.round(ov.summary.cache_hit_rate_24h * 100)).toBe(87)
    expect(ov.summary.headline).toContain("3.8 days Claude Code")
    expect(claude.has_demand).toBe(true)
    expect(ov.summary.headline).toContain("14+ days Muse")
    expect(ov.summary.headline).not.toContain("14.0 days")
    expect(ov.summary.attention.map((a) => a.kind).sort()).toEqual(["needs_signin", "validation_required"])
  })

  test("usage totals close across models and targets", async () => {
    const u = await demoFetch<UsageResponse>("GET", "/api/usage?hours=24")
    const byModel = Object.values(u.by_model).reduce((s, t) => s + t.requests, 0)
    const byTarget = Object.values(u.by_target).reduce((s, t) => s + t.requests, 0)
    expect(byModel).toBe(4334)
    expect(u.overall.requests).toBe(byModel)
    expect(Math.abs(byTarget - byModel)).toBeLessThanOrEqual(Object.keys(u.by_target).length)
    expect(u.overall.paid_api_usd).toBeCloseTo(25.35, 2)
  })

  test("every grant has a recommendation and the plan stays secret-free", async () => {
    const r = await demoFetch<ResetsResponse>("GET", "/api/resets")
    expect(r.plan.recommendations).toHaveLength(3)
    expect(JSON.stringify(r)).not.toMatch(/sk-|token|password/i)
  })

  test("Antigravity and Muse refuse HTTP OAuth", async () => {
    await expect(demoFetch("PATCH", "/api/accounts/ag-ultra-1", { http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
    await expect(demoFetch("PATCH", "/api/accounts/muse-1", { http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
  })

  test("renames validate like the router", async () => {
    for (const label of ["", "   ", "a\nb", "x".repeat(129)]) {
      await expect(demoFetch("PATCH", "/api/accounts/codex-pro-2", { label })).rejects.toMatchObject({ status: 400 })
    }
    await expect(demoFetch("PATCH", "/api/accounts/codex-pro-2", {})).rejects.toMatchObject({ status: 400 })
    // A refused field refuses the whole patch.
    await expect(demoFetch("PATCH", "/api/accounts/ag-ultra-1", { label: "Other", http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
    const ag = await demoFetch<{ accounts: { id: string; label: string }[] }>("GET", "/api/accounts")
    expect(ag.accounts.find((a) => a.id === "ag-ultra-1")?.label).toBe("Antigravity Ultra #1")
    const r = await demoFetch<{ label: string }>("PATCH", "/api/accounts/codex-pro-2", { label: "  Spare  " })
    expect(r.label).toBe("Spare")
  })
})
