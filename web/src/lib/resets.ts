import { toast } from "@ui-sdk/react/toast"
import { ApiError, post } from "../api/client"
import type { AccountGrant, Recommendation, Redemption, SpendResponse } from "../api/types"
import { notifyInfo, notifyOk, notifyWarn } from "../components/ui"
import { scopeName } from "./format"
import { invalidate } from "./resource"

const NO_ANSWER = "No clear answer yet"
/** Only for a reset that never reached the provider. The tag or the title beside it says "not sent". */
const NOTHING_USED = "Nothing was used"
const SIGN_IN = "The account needs to be signed in again"
const NOT_AT_LIMIT = "The account was not at its limit"
const ALREADY_USED = "Already used"

/** The stored codes of a reset that went through. */
const REDEEMED = new Map([
  ["reset", "Limit cleared"],
  ["already_used", ALREADY_USED],
  ["already_redeemed", ALREADY_USED],
  ["reconciled from provider state", "Found to have gone through"],
])

/** The stored codes of a reset that was turned down. */
const REJECTED = new Map([
  ["not_limited", NOT_AT_LIMIT],
  ["nothing_to_reset", NOT_AT_LIMIT],
  ["ineligible", "The provider does not allow it for this account"],
  ["cooldown", "Too soon after the last reset"],
  ["no_credit", "No banked reset left"],
  ["account has no stored credential", SIGN_IN],
])

/** A code this portal does not know, with spaces; any other text as it is. */
const unknownDetail = (d: string) => (/^[a-z0-9_]+$/.test(d) ? d.replaceAll("_", " ").trim() : d)

function rejectedNote(d: string): string {
  if (d.startsWith("redeem endpoint unavailable")) return "The provider's reset service was not available"
  // The router's error type may put its own words before the sign-in note.
  if (d.startsWith("credential rejected") || /^(invalid input: )?needs_signin:/.test(d)) return SIGN_IN
  const http = /^HTTP \d+/.exec(d)
  if (http) return `The provider refused it (${http[0]})`
  return REJECTED.get(d) ?? (unknownDetail(d) || "No reason given")
}

/** What came of a redemption, in a few plain words, for its row and its toast. The stored codes are the router's own. */
export function redemptionNote(r: Redemption): string {
  if (r.earlier_try_at) return NO_ANSWER
  if (r.not_sent) return r.sign_in_needed ? SIGN_IN : NOTHING_USED
  const d = r.detail?.trim() ?? ""
  switch (r.status) {
    case "redeemed":
      return REDEEMED.get(d) ?? (unknownDetail(d) || "It went through")
    case "rejected":
      return rejectedNote(d)
    case "ambiguous":
      return NO_ANSWER
    default:
      return "Waiting for the provider"
  }
}

/** Tells the person what the router actually did with a spend; only `redeemed` is a success. */
export function reportSpend(r: Redemption) {
  switch (r.status) {
    case "redeemed":
      notifyOk("Reset spent", redemptionNote(r))
      return
    case "rejected":
      if (r.not_sent) notifyWarn("Reset not sent", redemptionNote(r))
      else toast.error("Reset not spent", { description: redemptionNote(r) })
      return
    case "ambiguous":
      notifyWarn("Checking with provider", "Safe to retry after the next poll")
      return
    default:
      notifyInfo("Spend already in progress")
  }
}

/** Redeems a banked reset now and reports the router's answer. */
export async function spendReset(grantId: string) {
  try {
    const r = await post<SpendResponse>(`/api/resets/${encodeURIComponent(grantId)}/spend`)
    reportSpend(r.redemption)
  } catch (e) {
    if (e instanceof ApiError && e.status === 409) notifyInfo("Spend already in progress")
    else throw e
  } finally {
    invalidate()
  }
}

/**
 * A scoped reset that keeps the reset date also refunds that model's share of
 * the shared limits, unless the provider says it does not.
 */
export function givesBackWeekly(g: AccountGrant): boolean {
  if (g.scope.type !== "scoped" || g.restarts_week) return false
  return g.gives_back_weekly ?? (g.clears.includes("scoped_weekly") && !g.clears.includes("seven_day"))
}

/** What using a banked reset does, for its confirm dialog. Forecast and the account drawer share it. */
export function resetEffect(g: AccountGrant): string {
  if (g.restarts_week) return "Clears the limit now and restarts this account's week; its upcoming natural refill is lost."
  if (g.scope.type === "scoped" && givesBackWeekly(g))
    return `Clears ${scopeName(g.scope.value)} usage and restores its share of your 5-hour and weekly limits. The account keeps its reset date.`
  return "Clears the limit now. The account keeps its reset date."
}

function scheduledAt(r: Recommendation | undefined): string | null {
  return r?.scheduled_at ?? (r?.action.type === "schedule_at" ? r.action.at : null)
}

/** Not on hold, by the plan or by policy. */
function notHeld(r: Recommendation): boolean {
  return r.effective_mode !== "hold" && r.action.type !== "hold"
}

/**
 * The one reset worth acting on: due now first, then the soonest planned one. Held resets never lead, nor do
 * planned ones without any gain. A reset due now always counts: one that restarts the week under demand the
 * account cannot carry gains no runway over the horizon, yet keeps work going now.
 */
export function focusRecommendation(recs: Recommendation[]): Recommendation | null {
  const live = recs.filter((r) => notHeld(r) && (r.action.type === "spend_now" || r.hours_gained > 0 || r.api_usd_saved > 0))
  const due = live.find((r) => r.action.type === "spend_now")
  if (due) return due
  return (
    live
      .filter((r) => scheduledAt(r))
      .sort((a, b) => Date.parse(scheduledAt(a)!) - Date.parse(scheduledAt(b)!))[0] ?? null
  )
}

/** Whether any reset not on hold is due now, planned for later, or neither. */
export function resetOutlook(recs: Recommendation[]): "due" | "planned" | "none" {
  const active = recs.filter((r) => notHeld(r) && r.action.type !== "wait")
  if (active.some((r) => r.action.type === "spend_now" || r.action.type === "harvest")) return "due"
  if (active.some((r) => r.action.type === "schedule_at")) return "planned"
  return "none"
}

export { scheduledAt }
