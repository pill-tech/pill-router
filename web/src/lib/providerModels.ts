import { ApiError, get } from "../api/client"
import type { ProviderModel, ProviderModelsResponse } from "../api/types"

/**
 * Models whose id or name holds every word of `query`, ignoring case. A blank query keeps them all.
 */
export function filterModels(models: ProviderModel[], query: string): ProviderModel[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean)
  if (words.length === 0) return models
  return models.filter((m) => {
    const hay = `${m.id} ${m.display_name ?? ""}`.toLowerCase()
    return words.every((w) => hay.includes(w))
  })
}

export type ModelLoad =
  | { state: "loading" }
  | { state: "ready"; models: ProviderModel[]; truncated: boolean }
  | { state: "unsupported" }
  | { state: "failed"; message: string }

/** `GET /api/providers/{id}/models`. A router without the endpoint (404/405) or a reply without a list is "unsupported". */
export async function loadProviderModels(id: string, refresh: boolean, signal?: AbortSignal): Promise<ModelLoad> {
  try {
    const r = await get<ProviderModelsResponse | null>(`/api/providers/${encodeURIComponent(id)}/models${refresh ? "?refresh=1" : ""}`, { signal })
    if (!r || !Array.isArray(r.models)) return { state: "unsupported" }
    return { state: "ready", models: r.models, truncated: !!r.truncated }
  } catch (e) {
    if (e instanceof ApiError && (e.status === 404 || e.status === 405) && e.kind !== "upstream_error") return { state: "unsupported" }
    throw e
  }
}

/**
 * Why a list failed, in plain words. The router's reason arrives already redacted, e.g.
 * "could not list the models of `x`: credential was rejected".
 */
export function failureWords(e: unknown): string {
  if (e instanceof ApiError && e.status === 0) return "Can't reach the router."
  const m = e instanceof Error ? e.message.toLowerCase() : ""
  if (m.includes("credential was rejected")) return "Its key was rejected."
  if (m.includes("timed out")) return "Timed out loading models."
  if (m.includes("could not connect")) return "Couldn't reach the API."
  return "Couldn't load its models."
}

export type Capability = "image" | "reasoning"

/** Capability filters, built only from what the model list reports. */
export const CAPABILITIES: ReadonlyArray<{ value: Capability; label: string; has: (m: ProviderModel) => boolean }> = [
  { value: "image", label: "Image generation", has: (m) => m.image_generation === true },
  { value: "reasoning", label: "Reasoning", has: (m) => (m.efforts?.length ?? 0) > 0 },
]

export const hasCapability = (m: ProviderModel, c: Capability) => CAPABILITIES.find((x) => x.value === c)!.has(m)
