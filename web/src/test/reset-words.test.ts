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

const SIGN_IN = "The account needs to be signed in again"
const UNAVAILABLE = "The provider's reset service was not available"
const EARLIER = "2026-12-04T09:00:00Z"

const WORDS: Array<[RedemptionStatus, string, string]> = [
  ["redeemed", "reset", "Limit cleared"],
  ["redeemed", "already_used", "Already used"],
  ["redeemed", "already_redeemed", "Already used"],
  ["redeemed", "reconciled from provider state", "Found to have gone through"],
  ["rejected", "not_limited", "The account was not at its limit"],
  ["rejected", "nothing_to_reset", "The account was not at its limit"],
  ["rejected", "ineligible", "The provider does not allow it for this account"],
  ["rejected", "cooldown", "Too soon after the last reset"],
  ["rejected", "no_credit", "No banked reset left"],
  ["rejected", "redeem endpoint unavailable (HTTP 404: gone); cooling down", UNAVAILABLE],
  ["rejected", "credential rejected (HTTP 401/403)", SIGN_IN],
  ["rejected", "needs_signin: account `acct-1` has no credential", SIGN_IN],
  // As the router's error type writes it.
  ["rejected", "invalid input: needs_signin: account `acct-1`: refresh refused", SIGN_IN],
  ["rejected", "account has no stored credential", SIGN_IN],
  ["rejected", "HTTP 400: {\"error\":\"private text\"}", "The provider refused it (HTTP 400)"],
  ["rejected", "HTTP 503", "The provider refused it (HTTP 503)"],
  ["ambiguous", "", "No clear answer yet"],
  ["ambiguous", "HTTP 500: private text", "No clear answer yet"],
  ["ambiguous", "result `other`", "No clear answer yet"],
  ["pending", "", "Waiting for the provider"],
  ["pending", "reset", "Waiting for the provider"],
  ["in_flight", "", "Waiting for the provider"],
  ["in_flight", "HTTP 500: private text", "Waiting for the provider"],
  // Unknown: a bare code gets spaces, any other text stays, an empty one gets a neutral phrase.
  ["redeemed", "partly_reset_2", "partly reset 2"],
  ["rejected", "plan_changed", "plan changed"],
  ["rejected", "constructor", "constructor"],
  ["redeemed", "Week restarted", "Week restarted"],
  ["rejected", "Try again on Monday", "Try again on Monday"],
  ["redeemed", "", "It went through"],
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
    for (const [status, detail] of WORDS) expect(redemptionNote(make(status, detail))).not.toMatch(/nothing was used/i)
  })
})

describe("reportSpend", () => {
  test.each(WORDS.filter(([s]) => s === "redeemed" || s === "rejected"))("%s, %j: the toast says what the row says", (status, detail, words) => {
    reportSpend(make(status, detail))
    if (status === "redeemed") expect(toastMock).toHaveBeenCalledExactlyOnceWith("Reset spent", { description: words })
    else expect(toastMock.error).toHaveBeenCalledExactlyOnceWith("Reset not spent", { description: words })
  })
})
