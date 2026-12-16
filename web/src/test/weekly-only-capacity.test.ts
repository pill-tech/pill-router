import { describe, expect, test } from "vitest"
import type { Account, QuotaBucket } from "../api/types"
import { deriveAccountCapacity, poolSegments, shortFill, weekFill } from "../lib/capacity"

const NOW = Date.parse("2026-12-04T10:00:00Z")
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h: number): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null })

/** A Google Workspace Antigravity account: one weekly `gemini` window, no 5h window and no `claude_gpt` family. */
function weeklyOnly(used: number): Account {
  return {
    id: "ws",
    provider: "antigravity",
    label: "Weekly only",
    plan_tier: "ultra",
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
    buckets: [bucket("family_seven_day:gemini", used, 72)],
    lock: null,
    active_sessions: 0,
    grants: [],
  }
}

const finite = (c: ReturnType<typeof deriveAccountCapacity>) =>
  [c.usable_now_pct, c.trapped_week_pct, c.unlock_adds_pct, c.week_left_pct ?? 0, c.tier_weight].every(Number.isFinite)

describe("weekly-only Antigravity accounts", () => {
  test("read their week alone, as the router does, with no 5h bar", () => {
    const c = deriveAccountCapacity(weeklyOnly(40), NOW)
    expect(c).toMatchObject({
      state: "ready",
      binding: "family_seven_day:gemini",
      short_left_pct: null,
      short_resets_at: null,
      week_left_pct: 60,
      usable_now_pct: 60,
      trapped_week_pct: 0,
      quota_known: true,
    })
    expect(finite(c)).toBe(true)
    expect(c.families).toHaveLength(1)
    expect(c.families[0]).toMatchObject({ family: "gemini", short_left_pct: null, week_left_pct: 60, usable_now_pct: 60, trapped_week_pct: 0, eligible: true })
    expect(shortFill(c)).toBeNull()
    expect(weekFill(c)).toEqual({ solid: 60, hatched: 0 })
    const seg = poolSegments([c])[0]!
    expect(seg.now).toEqual({ solid: 60, hatched: 0 })
    expect(seg.week).toEqual({ solid: 60, hatched: 0 })
    expect(Number.isFinite(seg.share)).toBe(true)
  })

  test("a spent week is week spent, never a wait on a 5h window it lacks", () => {
    const c = deriveAccountCapacity(weeklyOnly(100), NOW)
    expect(c).toMatchObject({
      state: "week_spent",
      binding: "family_seven_day:gemini",
      short_left_pct: null,
      week_left_pct: 0,
      usable_now_pct: 0,
      trapped_week_pct: 0,
      unlock_at: inH(72),
      unlock_adds_pct: 100,
      exhausted_scopes: ["gemini"],
    })
    expect(finite(c)).toBe(true)
    expect(shortFill(c)).toBeNull()
    expect(weekFill(c)).toEqual({ solid: 0, hatched: 0 })
  })

  test("the tightest family names the binding window, the 5h one only when it holds less", () => {
    const a = weeklyOnly(10)
    a.buckets = [bucket("family_five_hour:claude_gpt", 70, 2), bucket("family_seven_day:claude_gpt", 20, 72), bucket("family_seven_day:gemini", 10, 72)]
    expect(deriveAccountCapacity(a, NOW).binding).toBe("family_five_hour:claude_gpt")
  })
})
