import { beforeEach, describe, expect, test, vi } from "vitest"
import type { Redemption, RedemptionStatus } from "../api/types"
import { redemptionNote, reportSpend } from "../lib/resets"

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), warning: vi.fn(), info: vi.fn(), success: vi.fn() }))
vi.mock("@ui-sdk/react/toast", async (orig) => ({ ...(await orig<object>()), toast: toastMock }))
beforeEach(() => vi.clearAllMocks())

const make = (status: RedemptionStatus, detail: string, more: Partial<Redemption> = {}): Redemption => ({
  request_id: "rdm-1",
  grant_id: "g-secret-grant",
  account_id: "acct-1",
  status,
  detail,
  attempts: 1,
  trigger: "manual",
  created_at: "2026-12-04T09:12:00Z",
  updated_at: "2026-12-04T09:12:01Z",
  ...more,
})

const SIGN_IN = "Account sign-in needed"
const UNAVAILABLE = "Resets unavailable"
const EARLIER = "2026-12-04T09:00:00Z"

const WORDS: Array<[RedemptionStatus, string, string | undefined]> = [
  ["redeemed", "reset", "Limit cleared"],
  ["redeemed", "already_used", "Already used"],
  ["redeemed", "already_redeemed", "Already used"],
  ["redeemed", "reconciled from provider state", "Confirmed with provider"],
  ["rejected", "not_limited", "Limit not reached"],
  ["rejected", "nothing_to_reset", "Limit not reached"],
  ["rejected", "ineligible", "Account not eligible"],
  ["rejected", "cooldown", "Provider asked to wait"],
  ["rejected", "no_credit", "No banked reset left"],
  ["rejected", "redeem endpoint unavailable (HTTP 404: gone); cooling down", UNAVAILABLE],
  // Older routers do not say which of the two it was. A 403 alone does not call for a sign-in.
  ["rejected", "credential rejected (HTTP 401/403)", SIGN_IN],
  ["rejected", "credential rejected (HTTP 403)", "Provider error 403"],
  ["rejected", "profile lookup failed (HTTP 403 Forbidden)", "Provider error 403"],
  ["rejected", "needs_signin: account `acct-1` has no credential", SIGN_IN],
  // As the router's error type writes it.
  ["rejected", "invalid input: needs_signin: account `acct-1`: refresh refused", SIGN_IN],
  ["rejected", "account has no stored credential", SIGN_IN],
  ["rejected", "profile lookup failed (HTTP 401 Unauthorized)", SIGN_IN],
  ["rejected", "profile has no organization uuid", "No organization found"],
  ["rejected", "HTTP 400: {\"error\":\"private text\"}", "Provider error 400"],
  ["rejected", "HTTP 503", "Provider error 503"],
  ["ambiguous", "", "No clear answer yet"],
  ["ambiguous", "HTTP 500: private text", "No clear answer yet"],
  ["ambiguous", "result `other`", "No clear answer yet"],
  // Nothing to add to "Queued", "In progress" and "Spent".
  ["pending", "", undefined],
  ["pending", "reset", undefined],
  ["in_flight", "", undefined],
  ["in_flight", "HTTP 500: private text", undefined],
  // Unknown: a bare code becomes words, any other text stays.
  ["redeemed", "partly_reset_2", "Partly reset 2"],
  ["rejected", "plan_changed", "Plan changed"],
  ["rejected", "constructor", "Constructor"],
  ["redeemed", "Week restarted", "Week restarted"],
  ["rejected", "Try again on Monday", "Try again on Monday"],
  ["rejected", "profile lookup failed (HTTP 500 Internal Server Error)", "profile lookup failed (HTTP 500 Internal Server Error)"],
  ["redeemed", "", undefined],
  ["rejected", "", "No reason given"],
  ["rejected", "  ", "No reason given"],
]

describe("redemptionNote", () => {
  test.each(WORDS)("%s, %j: %s", (status, detail, words) => {
    // An older router leaves the fields out; a newer one sends them empty.
    expect(redemptionNote(make(status, detail))).toBe(words)
    expect(redemptionNote(make(status, detail, { not_sent: false, earlier_try_at: null, sign_in_needed: false }))).toBe(words)
  })

  test("a reset that was not sent used nothing, or needs a sign-in", () => {
    const d = "not sent: no token"
    expect(redemptionNote(make("rejected", d, { not_sent: true }))).toBe("Nothing was used")
    expect(redemptionNote(make("rejected", d, { not_sent: true, earlier_try_at: null, sign_in_needed: false }))).toBe("Nothing was used")
    expect(redemptionNote(make("rejected", d, { not_sent: true, sign_in_needed: true }))).toBe(SIGN_IN)
  })

  test("an earlier try that may have gone through comes first", () => {
    const d = `[earlier try ended ${EARLIER}] not sent: no token`
    expect(redemptionNote(make("ambiguous", d, { not_sent: true, earlier_try_at: EARLIER }))).toBe("No clear answer yet")
    expect(redemptionNote(make("ambiguous", d, { not_sent: true, earlier_try_at: EARLIER, sign_in_needed: true }))).toBe("No clear answer yet")
    expect(redemptionNote(make("rejected", d, { not_sent: true, earlier_try_at: EARLIER }))).toBe("No clear answer yet")
  })

  test("only a reset that was not sent says nothing was used", () => {
    for (const [status, detail] of WORDS) expect(redemptionNote(make(status, detail)) ?? "").not.toMatch(/nothing was used/i)
  })
})

describe("reportSpend", () => {
  test.each(WORDS.filter(([s]) => s === "redeemed" || s === "rejected"))("%s, %j: the toast says what the row says", (status, detail, words) => {
    reportSpend(make(status, detail))
    if (status === "redeemed") expect(toastMock).toHaveBeenCalledExactlyOnceWith("Reset spent", words ? { description: words } : undefined)
    else expect(toastMock.error).toHaveBeenCalledExactlyOnceWith("Reset not spent", { description: words })
  })
})
