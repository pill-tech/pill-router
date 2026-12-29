import { act, render, screen } from "@testing-library/react"
import { afterEach, describe, expect, test, vi } from "vitest"
import type { Account, QuotaBucket } from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { AccountRow, planName } from "../components/Capacity"
import { deriveAccountCapacity, deriveSnapshot, familyMissing, groupView, poolSegments, tierWeight, weekFill } from "../lib/capacity"
import { stubFetchWithDemo } from "./fetch-demo"

const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h: number): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null })

function acct(over: Partial<Account> = {}): Account {
  return {
    id: "ws-1",
    provider: "antigravity",
    label: "Workspace one",
    plan_tier: "ws-gemini-teams-premium-tier",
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
    buckets: [bucket("family_seven_day:gemini", 20, 100)],
    lock: null,
    active_sessions: 0,
    grants: [],
    ...over,
  }
}

afterEach(() => vi.unstubAllGlobals())

describe("Workspace plan tiers", () => {
  test("plan names read as the plans are sold, never as internal ids", () => {
    expect(planName("ws-gemini-teams-premium-tier")).toBe("Team Premium")
    expect(planName("ws_gemini_teams_premium")).toBe("Team Premium")
    expect(planName("ws-gemini-teams-standard-tier")).toBe("Team Standard")
    expect(planName("ws_gemini_teams_standard")).toBe("Team Standard")
    expect(planName("g1-ultra-tier")).toBe("AI Ultra")
    expect(planName("g1-ultra")).toBe("AI Ultra")
    expect(planName("ai-ultra")).toBe("AI Ultra")
    expect(planName("ultra")).toBe("AI Ultra")
    expect(planName("g1-pro-tier")).toBe("AI Pro")
    expect(planName("g1_pro")).toBe("AI Pro")
    expect(planName("free-tier")).toBe("Free")
    expect(planName("free")).toBe("Free")
    expect(planName("standard-tier")).toBe("Standard")
    // Everything else keeps its existing formatting.
    expect(planName("max_20x")).toBe("Max 20x")
    expect(planName("max_5x")).toBe("Max 5x")
    expect(planName("plus")).toBe("Plus")
    expect(planName("")).toBe("")
    expect(planName(null)).toBe("")
  })

  test("a plan still being read shows Pending, but a known plan wins", () => {
    expect(planName("", true)).toBe("Pending")
    expect(planName("free-tier", true)).toBe("Pending")
    expect(planName("free", true)).toBe("Pending")
    expect(planName("ws-gemini-teams-premium-tier", true)).toBe("Team Premium")
    expect(planName("free-tier", false)).toBe("Free")
  })

  test("tier weights mirror the planner's nominal weights", () => {
    const want: Record<string, number> = {
      "ws-gemini-teams-premium-tier": 2.5,
      ws_gemini_teams_premium: 2.5,
      "ws-gemini-teams-standard-tier": 1,
      ws_gemini_teams_standard: 1,
      "g1-ultra-tier": 10,
      g1_ultra: 10,
      "AI-Ultra": 10,
      ultra: 10,
      "g1-pro-tier": 1,
      g1_pro: 1,
      promax: 5,
      "Pro-Max": 5,
      max_5x: 5,
      max_20x: 20,
      "free-tier": 0.2,
      free: 0.2,
      "10x": 10,
      mystery: 1,
      "": 1,
    }
    for (const [tier, w] of Object.entries(want)) expect(tierWeight(tier), tier).toBe(w)
  })

  test("a weekly-only Team Premium row shows its plan and no 5 hour bar", () => {
    const a = acct()
    const cap = deriveAccountCapacity(a, NOW)
    expect(cap.tier_weight).toBe(2.5)
    const { container } = render(<AccountRow cap={cap} account={a} now={NOW} onOpen={() => {}} />)
    expect(container.querySelector(".a-plan")).toHaveTextContent("Team Premium")
    expect(container.textContent).not.toMatch(/\bws\b|gemini teams/i)
    expect(container.textContent).not.toContain("NaN")
  })

  test("a just-signed-in Workspace row reads Pending until its plan arrives", () => {
    const a = acct({ plan_tier: "free-tier", plan_tier_pending: true })
    const cap = deriveAccountCapacity(a, NOW)
    const { container } = render(<AccountRow cap={cap} account={a} now={NOW} onOpen={() => {}} />)
    expect(container.querySelector(".a-plan")).toHaveTextContent("Pending")
  })
})

describe("mixed Antigravity fleet under Claude + GPT demand", () => {
  const ultra = acct({
    id: "u",
    label: "Ultra",
    plan_tier: "g1-ultra-tier",
    buckets: [
      bucket("family_five_hour:claude_gpt", 0, 2),
      bucket("family_seven_day:claude_gpt", 80, 100),
      bucket("family_five_hour:gemini", 0, 2),
      bucket("family_seven_day:gemini", 0, 100),
    ],
  })
  const ws = acct({ buckets: [bucket("family_seven_day:gemini", 10, 100)] })

  test("the pool strip leaves out a Workspace account that has no Claude + GPT quota", () => {
    const caps = [deriveAccountCapacity(ultra, NOW), deriveAccountCapacity(ws, NOW)]
    const segs = poolSegments(caps, "claude_gpt")
    expect(segs).toHaveLength(1)
    expect(segs[0]!.account.account_id).toBe("u")
    expect(segs[0]!.share).toBe(1)
    expect(segs[0]!.week.solid + segs[0]!.week.hatched).toBeLessThanOrEqual(20)
    // Read for that group on its own, it has nothing.
    const v = groupView(caps[1]!, "claude_gpt")
    expect(v.usable_now_pct).toBe(0)
    expect(v.week_left_pct).toBe(0)
    expect(v.trapped_week_pct).toBe(0)
    expect(weekFill(v)).toEqual({ solid: 0, hatched: 0 })
    // Both serve Gemini, flagship Gemini read from the gemini window.
    expect(poolSegments(caps, "gemini")).toHaveLength(2)
    expect(groupView(caps[1]!, "gemini_argon").usable_now_pct).toBe(90)
  })

  test("a Team Premium seat weighs a quarter of an Ultra in the pool", () => {
    const at = (id: string, plan_tier: string, used: number) =>
      acct({ id, plan_tier, buckets: [bucket("family_five_hour:gemini", used, 2), bucket("family_seven_day:gemini", used, 100)] })
    const seats = ["s1", "s2", "s3", "s4"].map((id) => at(id, "ws-gemini-teams-premium-tier", 100))
    const snap = deriveSnapshot([at("u", "g1-ultra-tier", 0), ...seats], [], NOW)
    expect(snap.providers.find((p) => p.group === "gemini")).toMatchObject({ total_weight: 20, usable_now_pct: 50, week_left_pct: 50 })
  })

  test("a summary that hid Gemini never reads as missing Gemini", () => {
    const degraded = deriveAccountCapacity(acct({ id: "d", buckets: [bucket("family_seven_day:claude_gpt", 20, 100)] }), NOW)
    expect(poolSegments([degraded], "gemini")).toHaveLength(1)
    expect(groupView(degraded, "gemini")).toBe(degraded)
    expect(familyMissing(["claude_gpt"], "gemini")).toBe(false)
    expect(familyMissing(["gemini"], "claude_gpt")).toBe(true)
    expect(familyMissing(["gemini"], "gemini_argon")).toBe(false)
    expect(familyMissing(["gemini_argon"], "gemini")).toBe(true)
    expect(familyMissing([], "claude_gpt")).toBe(false)
  })
})

describe("account email", () => {
  test("the drawer shows the account's email quietly when it differs from the name", async () => {
    stubFetchWithDemo()
    const a = acct({ email: "person@workspace.example.invalid" })
    render(<AccountDrawer account={a} cap={deriveAccountCapacity(a, NOW)} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    expect(screen.getByText("person@workspace.example.invalid")).toBeInTheDocument()
    expect(screen.getAllByText(/Team Premium/).length).toBeGreaterThan(0)
    await act(async () => {})
  })

  test("the drawer leaves the email out when it is missing or already the name", async () => {
    stubFetchWithDemo()
    const same = acct({ label: "person@example.invalid", email: "person@example.invalid" })
    const { unmount } = render(<AccountDrawer account={same} cap={deriveAccountCapacity(same, NOW)} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    expect(screen.getAllByText("person@example.invalid")).toHaveLength(1)
    await act(async () => {})
    unmount()
    const none = acct({ email: null })
    const { container } = render(<AccountDrawer account={none} cap={deriveAccountCapacity(none, NOW)} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
    expect(document.querySelector(".drw-email")).toBeNull()
    expect(container).toBeTruthy()
    await act(async () => {})
  })
})
