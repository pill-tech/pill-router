import { toast } from "@ui-sdk/react/toast"
import { ApiError, post } from "../api/client"
import type { Recommendation, Redemption, SpendResponse } from "../api/types"
import { notifyInfo, notifyOk, notifyWarn } from "../components/ui"
import { invalidate } from "./resource"

/** Tells the person what the router actually did with a spend; only `redeemed` is a success. */
export function reportSpend(r: Redemption) {
  switch (r.status) {
    case "redeemed":
      notifyOk("Reset spent", r.detail || undefined)
      return
    case "rejected":
      toast.error("Reset not spent", { description: r.detail || "The provider refused it" })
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

function scheduledAt(r: Recommendation | undefined): string | null {
  return r?.scheduled_at ?? (r?.action.type === "schedule_at" ? r.action.at : null)
}

/**
 * The one reset worth acting on: due now first, then the soonest planned one. Held resets and plans without
 * any gain never lead.
 */
export function focusRecommendation(recs: Recommendation[]): Recommendation | null {
  const live = recs.filter((r) => r.effective_mode !== "hold" && r.action.type !== "hold" && (r.hours_gained > 0 || r.api_usd_saved > 0))
  const due = live.find((r) => r.action.type === "spend_now")
  if (due) return due
  return (
    live
      .filter((r) => scheduledAt(r))
      .sort((a, b) => Date.parse(scheduledAt(a)!) - Date.parse(scheduledAt(b)!))[0] ?? null
  )
}

export { scheduledAt }
