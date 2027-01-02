import { describe, expect, test } from "vitest"
import { demoFetch } from "../api/demo"
import { runwayLabel } from "../lib/runway"
import { laneAccounts } from "../lib/capacity"
import type { Account, DetailedForecast, OverviewResponse, ResetsResponse, UsageResponse, UsageSeries } from "../api/types"

describe("demo data adds up", () => {
  test("the capacity snapshot covers every account and pools them by plan weight", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    expect(ov.accounts).toHaveLength(26)
    const cap = ov.capacity!
    expect(cap.accounts.map((a) => a.account_id).sort()).toEqual(ov.accounts.map((a) => a.id).sort())
    // Antigravity comes as two lanes, each pooled over the accounts that report quota for it.
    expect(cap.providers.map((p) => (p.group ? `${p.provider}:${p.group}` : p.provider))).toEqual(["claude_code", "codex", "antigravity:gemini", "antigravity:claude_gpt", "muse", "grok"])
    for (const p of cap.providers) {
      const lane = laneAccounts(cap.accounts, p)
      const mine = lane.filter((a) => a.enabled && (!p.group || a.quota_known))
      const w = mine.reduce((s, a) => s + a.tier_weight, 0)
      const usable = mine.reduce((s, a) => s + a.tier_weight * a.usable_now_pct, 0) / w
      expect(p.usable_now_pct).toBeCloseTo(usable, 0)
      expect(p.counts.total).toBe(lane.length)
    }
    // The Workspace account is unmetered under Gemini and has no third-party lane at all.
    expect(cap.providers.find((p) => p.group === "gemini")).toMatchObject({ unmetered_accounts: 1, quota_known: true })
    expect(cap.providers.find((p) => p.group === "claude_gpt")!.counts.total).toBe(cap.accounts.filter((a) => a.provider === "antigravity").length - 1)
  })

  test("the showcase cases are all there", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const cap = ov.capacity!
    const acct = (id: string) => cap.accounts.find((a) => a.account_id === id)!
    // Trapped: a full 5h window over half a week, next to a spent week.
    expect(acct("codex-pro-1")).toMatchObject({ state: "waiting_5h", usable_now_pct: 0, trapped_week_pct: 50 })
    expect(acct("codex-pro-2")).toMatchObject({ state: "week_spent", usable_now_pct: 0 })
    expect(cap.providers.find((p) => p.provider === "codex")).toMatchObject({ usable_now_pct: 0, trapped_week_pct: 25 })
    // A large fleet with every Wall state in it.
    const ag = cap.accounts.filter((a) => a.provider === "antigravity")
    expect(ag.length).toBeGreaterThan(12)
    expect(new Set(ag.map((a) => a.state))).toEqual(new Set(["ready", "waiting_5h", "week_spent", "needs_signin", "locked"]))
    // Opus spent while the week and Sonnet are healthy.
    expect(acct("cc-max-5")).toMatchObject({ state: "ready", exhausted_scopes: ["omelette"] })
    // Stale, weekly-only, low and estimated.
    expect(Date.now() - Date.parse(acct("cc-max-3").updated_at!)).toBeGreaterThan(15 * 60_000)
    expect(acct("muse-1").short_left_pct).toBeNull()
    expect(acct("cc-max-2").low).toBe(true)
    expect(ag.every((a) => a.calibrated === false)).toBe(true)
    expect(acct("cc-max-1").calibrated).toBe(true)
  })

  test("runway and cache hit match the headline", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const claude = ov.summary.runway.find((r) => r.provider === "claude_code")!
    expect(claude.has_demand).toBe(true)
    expect(ov.summary.headline).toContain(`${runwayLabel(claude)} Claude Code`)
    expect(Math.round(ov.summary.cache_hit_rate_24h * 100)).toBe(87)
    expect(ov.summary.headline).toContain("Antigravity (Gemini)")
    expect(ov.summary.headline).toContain("Antigravity (Third-party models)")
    expect(ov.summary.headline).toContain("No recent usage: Muse")
    expect(ov.summary.headline).not.toContain("14.0 days")
    // One alert for the never-served seat, one for the drained domain (never one per seat).
    expect(ov.summary.attention.map((a) => a.kind).sort()).toEqual(["account_health", "logins_ending", "needs_signin", "needs_signin", "needs_signin", "tenant_drain", "validation_required"])
    expect(ov.summary.usage_24h).toMatchObject({ requests: 4334, actual_api_usd: 25.35 })
  })

  test("next up skips accounts that can't serve, in plain words", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const gpt = ov.next_up!.find((n) => n.model === "gpt-6-astra")!
    expect(gpt.next).toMatchObject({ kind: "api", label: "OpenAI API" })
    expect(gpt.skipped.map((s) => s.plain_reason)).toEqual(["Weekly cap spent", "5h window full", "Circuit open"])
    expect(gpt.skipped[0]!.resets_at).not.toBeNull()
  })

  test("the forecast runs hour by hour with both scenarios", async () => {
    const f = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=48&provider=codex")
    expect(f.horizon_hours).toBe(48)
    expect(Object.keys(f.series)).toEqual(["codex"])
    const pts = f.series.codex!
    expect(pts).toHaveLength(48)
    expect(pts[0]!.outcome_without).toBe("paid_api")
    expect(pts[0]!.usable_pct_with).toBeGreaterThan(pts[0]!.usable_pct_without)
    expect(f.swimlanes.map((l) => l.account_id)).toEqual(["codex-pro-1", "codex-pro-2"])
    expect(f.paid_api.saved_usd).toBeGreaterThan(0)
  })

  test("usage series buckets add up to the window", async () => {
    const s = await demoFetch<UsageSeries>("GET", "/api/usage/series?hours=24&group=model")
    expect(s.points).toHaveLength(24)
    expect(s.bucket_kind).toBe("hour")
    expect(s.series_keys.map((k) => k.key)).toContain("claude-opus-5-5")
    const sum = s.points.reduce((x, p) => x + p.requests, 0)
    expect(s.totals.requests).toBe(sum)
    expect(s.totals.saved_vs_api_usd).toBeCloseTo(s.totals.api_equiv_usd - s.totals.actual_api_usd, 1)
    const daily = await demoFetch<UsageSeries>("GET", "/api/usage/series?hours=720&group=provider")
    expect(daily.bucket_kind).toBe("day")
    expect(daily.points).toHaveLength(30)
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

  test("a new Claude Code sign-in starts on HTTP OAuth unless the caller says no", async () => {
    type Done = { account: { id: string; provider: string; http_oauth_enabled: boolean } }
    const add = async (body: Record<string, unknown>) => {
      const s = await demoFetch<{ flow_id: string }>("POST", "/api/accounts/signin/start", body)
      return (await demoFetch<Done>("POST", "/api/accounts/signin/complete", { flow_id: s.flow_id, input: "code" })).account
    }
    expect((await add({ provider: "claude_code", label: "Fresh" })).http_oauth_enabled).toBe(true)
    expect((await add({ provider: "claude_code", label: "Opt out", http_oauth_enabled: false })).http_oauth_enabled).toBe(false)
    expect((await add({ provider: "codex", label: "Fresh" })).http_oauth_enabled).toBe(false)
    expect((await add({ provider: "grok", label: "Fresh" })).http_oauth_enabled).toBe(false)
    await expect(demoFetch("POST", "/api/accounts/signin/start", { provider: "muse", label: "x", http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
    await expect(
      demoFetch("POST", "/api/accounts/signin/start", { provider: "claude_code", account_id: "cc-max-4", http_oauth_enabled: true }),
    ).rejects.toMatchObject({ status: 400 })
  })

  test("Antigravity and Muse refuse HTTP OAuth; a Grok account starts without it and takes it", async () => {
    await expect(demoFetch("PATCH", "/api/accounts/ag-ultra-1", { http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
    await expect(demoFetch("PATCH", "/api/accounts/muse-1", { http_oauth_enabled: true })).rejects.toMatchObject({ status: 422 })
    const grok = async () =>
      (await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts.find((a) => a.id === "grok-1")!
    expect(await grok()).toMatchObject({ http_oauth_supported: true, http_oauth_enabled: false })
    await demoFetch("PATCH", "/api/accounts/grok-1", { http_oauth_enabled: true })
    expect((await grok()).http_oauth_enabled).toBe(true)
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

describe("account health in the demo forecast", () => {
  test("an excluded account's resets are never unlocks of the pool", async () => {
    const f = await demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=168")
    const excluded = ["ag-ultra-8", "ag-ultra-10", "ag-ultra-11"]
    expect(f.unlocks.filter((u) => excluded.includes(u.account_id))).toEqual([])
    expect(f.waste_risks.filter((w) => excluded.includes(w.account_id))).toEqual([])
  })
})
