import type { Account, Attention, DrainedDomain, HealthAttention, QuotasSummary, TenantDrainAttention } from "../api/types"

export const isHealthAttention = (a: Attention): a is HealthAttention => a.kind === "account_health"
export const isTenantDrain = (a: Attention): a is TenantDrainAttention => a.kind === "tenant_drain"

/** An enabled account the router found suspect or broken. */
export function isUnhealthy(a: Account): boolean {
  const s = a.account_health?.state
  return a.enabled && (s === "suspect" || s === "broken")
}

/**
 * Workspace domains whose seats all stopped serving: the summary's list, then any domain only a `tenant_drain`
 * alert names. One entry per domain.
 */
export function drainedDomains(summary: QuotasSummary | null | undefined): DrainedDomain[] {
  if (!summary) return []
  const out = new Map<string, DrainedDomain>()
  for (const d of summary.account_health?.drained_domains ?? []) if (!out.has(d.domain)) out.set(d.domain, d)
  for (const a of summary.attention ?? []) {
    if (isTenantDrain(a) && !out.has(a.domain)) out.set(a.domain, { domain: a.domain, plan_tier: a.plan_tier, accounts: a.accounts, since: a.since })
  }
  return [...out.values()]
}
