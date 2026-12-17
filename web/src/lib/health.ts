import type { Account, Attention, HealthAttention, Iso, QuotasSummary, TenantDrainAttention } from "../api/types"

export const isHealthAttention = (a: Attention): a is HealthAttention => a.kind === "account_health"
export const isTenantDrain = (a: Attention): a is TenantDrainAttention => a.kind === "tenant_drain"

/** An enabled account the router found suspect or broken. */
export function isUnhealthy(a: Account): boolean {
  const s = a.account_health?.state
  return a.enabled && (s === "suspect" || s === "broken")
}

/** A drained Workspace domain as the portal shows it: one per domain, whatever plans its seats are on. */
export interface DomainDrain {
  domain: string
  /** One plan, or several joined with ", ". */
  plan_tier: string
  /** The seats' ids, from the summary's list and the domain's alert. */
  accounts: string[]
  /** How many seats the domain has. */
  count: number
  since: Iso
}

/** The key a domain is grouped by: the domain alone, case-insensitive. */
export const domainKey = (d: string) => d.trim().toLowerCase()

function joinPlans(a: string, b: string): string {
  const parts = [...a.split(","), ...b.split(",")].map((t) => t.trim()).filter(Boolean)
  return [...new Set(parts)].join(", ")
}

/**
 * Workspace domains whose seats are all drained right now: the summary's list, then any domain only a `tenant_drain`
 * alert names. One entry per domain (case-insensitive), never one per (domain, plan).
 */
export function drainedDomains(summary: QuotasSummary | null | undefined): DomainDrain[] {
  if (!summary) return []
  type Entry = { d: DomainDrain; ids: Set<string> }
  const out = new Map<string, Entry>()
  const entry = (domain: string, plan: string, since: Iso): Entry => {
    const key = domainKey(domain)
    const had = out.get(key)
    if (had) {
      had.d.plan_tier = joinPlans(had.d.plan_tier, plan)
      if (Date.parse(since) < Date.parse(had.d.since)) had.d.since = since
      return had
    }
    const made: Entry = { d: { domain, plan_tier: joinPlans(plan, ""), accounts: [], count: 0, since }, ids: new Set<string>() }
    out.set(key, made)
    return made
  }
  for (const d of summary.account_health?.drained_domains ?? []) {
    const e = entry(d.domain, d.plan_tier, d.since)
    for (const id of d.accounts) e.ids.add(id)
  }
  for (const a of summary.attention ?? []) {
    if (!isTenantDrain(a)) continue
    const e = entry(a.domain, a.plan_tier, a.since)
    for (const id of Array.isArray(a.accounts) ? a.accounts : []) e.ids.add(id)
  }
  return [...out.values()].map(({ d, ids }) => ({ ...d, accounts: [...ids], count: ids.size }))
}
