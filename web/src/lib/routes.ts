import { useEffect, useState } from "react"
import { get } from "../api/client"
import type { ModelRoute, ModelsListResponse } from "../api/types"
import { useResource } from "./resource"

/** `GET /api/models`: the route list, plus wildcards and catalog status on newer routers. */
export function useRoutes() {
  return useResource<ModelsListResponse>("/api/models")
}

/**
 * `GET /api/models/{model}` for the selected model only: the list can hold hundreds of discovered
 * models, so they are never fetched up front. `refreshedAt` reloads it when the list reloads. A
 * reply for an earlier model or an earlier load is aborted and dropped, so it never flashes.
 */
export function useRoute(model: string | null, refreshedAt: Date | null) {
  const [state, setState] = useState<{ model: string; route?: ModelRoute; error?: unknown } | null>(null)
  const [tick, setTick] = useState(0)
  const stamp = refreshedAt?.getTime() ?? 0
  useEffect(() => {
    if (model === null) return
    const ctrl = new AbortController()
    get<ModelRoute>(`/api/models/${encodeURIComponent(model)}`, { signal: ctrl.signal }).then(
      (route) => {
        if (!ctrl.signal.aborted) setState({ model, route })
      },
      (error) => {
        if (!ctrl.signal.aborted) setState((s) => ({ model, route: s?.model === model ? s.route : undefined, error }))
      }
    )
    return () => ctrl.abort()
  }, [model, stamp, tick])
  const mine = model !== null && state?.model === model ? state : null
  return { route: mine?.route, error: mine?.error, reload: () => setTick((t) => t + 1) }
}
