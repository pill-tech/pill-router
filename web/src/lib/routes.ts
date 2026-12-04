import { useEffect, useState } from "react"
import { get } from "../api/client"
import type { ModelListEntry, ModelRoute } from "../api/types"
import { useResource } from "./resource"

export function useRoutes() {
  const list = useResource<{ models: ModelListEntry[] }>("/api/models")
  const [routes, setRoutes] = useState<Record<string, ModelRoute>>({})
  const [error, setError] = useState<unknown>(null)
  const names = list.data?.models.map((m) => m.model).join("\n") ?? null
  const stamp = list.updatedAt?.getTime() ?? 0
  useEffect(() => {
    if (names === null) return
    let live = true
    const models = names ? names.split("\n") : []
    Promise.all(models.map((m) => get<ModelRoute>(`/api/models/${encodeURIComponent(m)}`))).then(
      (rs) => {
        if (!live) return
        setRoutes(Object.fromEntries(rs.map((r) => [r.model, r])))
        setError(null)
      },
      (e) => live && setError(e)
    )
    return () => {
      live = false
    }
  }, [names, stamp])
  return { list, routes, error: list.error ?? error }
}
