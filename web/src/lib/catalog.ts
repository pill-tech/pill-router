import { post } from "../api/client"
import type { Account, ApiProvider, CatalogRefreshBody, CatalogRefreshSummary, DiscoveredSourceKind } from "../api/types"
import { notifyError, notifyInfo, notifyOk, notifyWarn } from "../components/ui"
import { plural } from "./format"
import { invalidate } from "./resource"

/** Toast for a finished refresh: off, failed, partly failed or done. */
export function notifyRefresh(res: CatalogRefreshSummary) {
  if (!res.enabled) {
    notifyInfo("Model discovery is off")
    return
  }
  const first = res.errors[0]
  if (first && res.refreshed_sources.length === 0) {
    notifyWarn("Catalog refresh failed", first.message)
    return
  }
  if (first) {
    notifyWarn("Catalog refreshed with errors", `${plural(res.errors.length, "source")} failed: ${first.message}`)
    return
  }
  notifyOk("Catalog refreshed", `${plural(res.discovered_models, "model")} from ${plural(res.refreshed_sources.length, "source")}`)
}

/**
 * `POST /api/models/refresh`: every source (`{}`) or one. Reloads every view afterwards. Never
 * throws: a router without the endpoint (405) or any other failure is a toast.
 */
export async function refreshCatalog(body: CatalogRefreshBody = {}): Promise<CatalogRefreshSummary | null> {
  try {
    const res = await post<CatalogRefreshSummary>("/api/models/refresh", body)
    notifyRefresh(res)
    return res
  } catch (e) {
    notifyError(e, "Catalog refresh failed")
    return null
  } finally {
    invalidate()
  }
}

/** Plain names for the accounts or API providers a discovered model came from (ids as a fallback). */
export function sourceLabels(kind: DiscoveredSourceKind, ids: string[], accounts: Account[], providers: ApiProvider[]): string[] {
  return ids.map((id) =>
    kind === "subscription" ? accounts.find((a) => a.id === id)?.label || id : providers.find((p) => p.id === id)?.name || id
  )
}

/** Comma-separated text to a clean list. */
export const splitList = (text: string) =>
  text
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean)
