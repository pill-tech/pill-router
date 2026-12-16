import { act, render, screen, within } from "@testing-library/react"
import { afterEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { Account, OverviewResponse, PoolCapacitySnapshot, QuotaBucket } from "../api/types"
import { Accounts } from "../views/Accounts"
import { Overview } from "../views/Overview"
import { openWallGroups, showList, stubFetchWithDemo } from "./fetch-demo"

/*
 * The capacity snapshot exactly as the router serialises it, not worked out by the portal: the Claude pair is
 * Rust's `bug_case_tightest_window_and_trapped_week` (crates/planner/src/capacity.rs), and the Codex pair carries
 * the router's 0-based `route_rank` (0 = next to serve), listed out of rank order on purpose.
 */
const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()

function routerJson(): string {
  return `{
  "generated_at": "${inH(0)}",
  "providers": [
    {
      "provider": "claude_code",
      "total_weight": 2.0,
      "usable_now_pct": 0.0,
      "week_left_pct": 25.0,
      "trapped_week_pct": 25.0,
      "counts": { "total": 2, "enabled": 2, "ready": 0, "low": 0, "waiting_5h": 1, "week_spent": 1, "group_spent": 0, "locked": 0, "needs_signin": 0, "disabled": 0 },
      "next_unlock": { "at": "${inH(2)}", "account_id": "b", "account_label": "Beta", "kind": "waiting_5h", "adds_account_pct": 50.0, "adds_pool_pct": 25.0 },
      "calibrated": false,
      "calibration_source": "nominal",
      "dry_at": null,
      "dry_at_with_resets": null,
      "days_runway": null,
      "days_runway_with_resets": null,
      "has_demand": false,
      "model_groups": []
    },
    {
      "provider": "codex",
      "total_weight": 2.0,
      "usable_now_pct": 70.0,
      "week_left_pct": 80.0,
      "trapped_week_pct": 10.0,
      "counts": { "total": 2, "enabled": 2, "ready": 2, "low": 0, "waiting_5h": 0, "week_spent": 0, "group_spent": 0, "locked": 0, "needs_signin": 0, "disabled": 0 },
      "next_unlock": null,
      "calibrated": false,
      "calibration_source": "nominal",
      "dry_at": null,
      "dry_at_with_resets": null,
      "days_runway": null,
      "days_runway_with_resets": null,
      "has_demand": false,
      "model_groups": []
    }
  ],
  "accounts": [
    {
      "account_id": "a", "label": "Alpha", "provider": "claude_code", "plan_tier": "pro", "enabled": true,
      "tier_weight": 1.0, "calibrated": false, "calibration_source": "nominal", "quota_known": true,
      "state": "week_spent", "low": false, "binding": "seven_day",
      "short_left_pct": 100.0, "short_resets_at": "${inH(4)}", "week_left_pct": 0.0, "week_resets_at": "${inH(72)}",
      "usable_now_pct": 0.0, "trapped_week_pct": 0.0, "unlock_at": "${inH(72)}", "unlock_adds_pct": 100.0,
      "route_rank": null, "scoped_caps": [], "families": [], "exhausted_scopes": [], "updated_at": "${inH(-0.05)}"
    },
    {
      "account_id": "b", "label": "Beta", "provider": "claude_code", "plan_tier": "pro", "enabled": true,
      "tier_weight": 1.0, "calibrated": false, "calibration_source": "nominal", "quota_known": true,
      "state": "waiting_5h", "low": false, "binding": "five_hour",
      "short_left_pct": 0.0, "short_resets_at": "${inH(2)}", "week_left_pct": 50.0, "week_resets_at": "${inH(100)}",
      "usable_now_pct": 0.0, "trapped_week_pct": 50.0, "unlock_at": "${inH(2)}", "unlock_adds_pct": 50.0,
      "route_rank": null, "scoped_caps": [], "families": [], "exhausted_scopes": [], "updated_at": "${inH(-0.05)}"
    },
    {
      "account_id": "x1", "label": "Codex One", "provider": "codex", "plan_tier": "pro", "enabled": true,
      "tier_weight": 1.0, "calibrated": false, "calibration_source": "nominal", "quota_known": true,
      "state": "ready", "low": false, "binding": "five_hour",
      "short_left_pct": 60.0, "short_resets_at": "${inH(3)}", "week_left_pct": 80.0, "week_resets_at": "${inH(90)}",
      "usable_now_pct": 60.0, "trapped_week_pct": 20.0, "unlock_at": null, "unlock_adds_pct": 0.0,
      "route_rank": 1, "scoped_caps": [], "families": [], "exhausted_scopes": [], "updated_at": "${inH(-0.05)}"
    },
    {
      "account_id": "x2", "label": "Codex Two", "provider": "codex", "plan_tier": "pro", "enabled": true,
      "tier_weight": 1.0, "calibrated": false, "calibration_source": "nominal", "quota_known": true,
      "state": "ready", "low": false, "binding": "seven_day",
      "short_left_pct": 100.0, "short_resets_at": null, "week_left_pct": 80.0, "week_resets_at": "${inH(40)}",
      "usable_now_pct": 80.0, "trapped_week_pct": 0.0, "unlock_at": null, "unlock_adds_pct": 0.0,
      "route_rank": 0, "scoped_caps": [], "families": [], "exhausted_scopes": [], "updated_at": "${inH(-0.05)}"
    }
  ]
}`
}

const bucket = (key: string, used: number, h: number | null): QuotaBucket => ({ key, used_pct: used, resets_at: h == null ? null : inH(h), eligible: true, ineligible_reason: null })

function acct(id: string, label: string, provider: Account["provider"], buckets: QuotaBucket[]): Account {
  return {
    id,
    provider,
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
  }
}

const ACCOUNTS: Account[] = [
  acct("a", "Alpha", "claude_code", [bucket("five_hour", 0, 4), bucket("seven_day", 100, 72)]),
  acct("b", "Beta", "claude_code", [bucket("five_hour", 100, 2), bucket("seven_day", 50, 100)]),
  acct("x1", "Codex One", "codex", [bucket("five_hour", 40, 3), bucket("seven_day", 20, 90)]),
  acct("x2", "Codex Two", "codex", [bucket("five_hour", 0, null), bucket("seven_day", 20, 40)]),
]

async function overviewFromRouter(): Promise<OverviewResponse> {
  const demo = await demoFetch<OverviewResponse>("GET", "/api/overview")
  const capacity = JSON.parse(routerJson()) as PoolCapacitySnapshot
  return { summary: { ...demo.summary, runway: [], attention: [] }, accounts: ACCOUNTS, capacity, next_up: [] }
}

afterEach(() => vi.unstubAllGlobals())

const nextBadges = (region: HTMLElement) => [...region.querySelectorAll(".arow2")].filter((r) => r.querySelector(".a-next")).map((r) => r.getAttribute("data-account"))

describe("the portal reads the router's own snapshot", () => {
  test("bug case: 0% Claude usable until the unlock, no solid ink, a quarter of the week trapped", async () => {
    stubFetchWithDemo({ "GET /api/overview": await overviewFromRouter(), "GET /api/providers": { providers: [] } })
    render(<Overview />)
    await screen.findByRole("heading", { level: 2, name: /^0% Claude usable until \S+/ })
    const block = screen.getByRole("region", { name: "Claude Code" })
    // Both account rows on screen, so the check covers their bars as well as the pool strips.
    await showList("Claude Code")
    expect(block.querySelectorAll(".arow2")).toHaveLength(2)
    expect(block.querySelectorAll(".cap-s")).toHaveLength(0)
    expect(within(block).getByText("Week left").nextElementSibling).toHaveTextContent("25%")
    expect(within(block).getByText("Trapped").nextElementSibling).toHaveTextContent("25%")
    // The stat under the headline is the headline provider's, not an average with Codex's 70%.
    expect(screen.getByText("Claude usable now").nextElementSibling).toHaveTextContent(/^0%$/)
    await act(async () => {})
  })

  test("route_rank 0 is the account served next, on Overview and Accounts", async () => {
    const ov = await overviewFromRouter()
    stubFetchWithDemo({ "GET /api/overview": ov, "GET /api/accounts": { accounts: ACCOUNTS }, "GET /api/providers": { providers: [] } })
    const { unmount } = render(<Overview />)
    const codex = await screen.findByRole("region", { name: "Codex" })
    // Rows sit in collapsed Wall groups until opened.
    await openWallGroups()
    expect(nextBadges(codex)).toEqual(["x2"])
    // Not ranked, so no Next among Claude's accounts.
    expect(nextBadges(screen.getByRole("region", { name: "Claude Code" }))).toEqual([])
    await act(async () => {})
    unmount()

    render(<Accounts />)
    const codexAccounts = await screen.findByRole("region", { name: "Codex" })
    await openWallGroups()
    expect(nextBadges(codexAccounts)).toEqual(["x2"])
    await act(async () => {})
  })
})
