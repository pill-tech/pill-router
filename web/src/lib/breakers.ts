import type { ApiProvider, ModelRoute } from "../api/types"

/** Whether `p`'s breaker for the upstream model behind route `model` refuses requests now. */
export function modelBreakerOpen(p: ApiProvider | undefined, model: string): boolean {
  const upstream = p?.model_aliases?.[model] ?? model
  const b = p?.health?.model_breakers?.find((x) => x.model === upstream)
  return !!b && (b.breaker === "open" || (b.breaker === "half_open" && b.probe_in_flight))
}

/** Routes with an API tier that lists `p`. */
export function routesServedBy(p: ApiProvider, routes: ModelRoute[]): ModelRoute[] {
  return routes.filter((r) => r.tiers.some((t) => t.target.kind === "api_provider_pool" && t.target.providers.includes(p.id)))
}
