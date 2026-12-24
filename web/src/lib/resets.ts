import { toast } from "@ui-sdk/react/toast"
import { ApiError, post } from "../api/client"
import type { AccountGrant, Recommendation, Redemption, SpendResponse } from "../api/types"
import { notifyInfo, notifyOk, notifyWarn } from "../components/ui"
import { ago, scopeName } from "./format"
import { invalidate } from "./resource"

const NOT_SENT = "Could not be sent to the provider"

/** What happened to a redemption, in one line. An unsent try's stored detail is the router's own note, never shown. */
export function redemptionNote(r: Redemption, now: number): string {
  if (r.earlier_try_at) return `No clear answer to the try ${ago(r.earlier_try_at, now)}`
  if (r.not_sent) return NOT_SENT
  return r.detail || r.grant_id
}

/** Tells the person what the router actually did with a spend; only `redeemed` is a success. */
export function reportSpend(r: Redemption) {
  switch (r.status) {
    case "redeemed":
      notifyOk("Reset spent", r.detail || undefined)
      return
    case "rejected":
      toast.error("Reset not spent", { description: r.not_sent ? NOT_SENT : r.detail || "The provider refused it" })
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
