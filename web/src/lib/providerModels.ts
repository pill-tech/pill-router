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

const ENC = new TextEncoder()

/** Longest pattern the router keeps in a discovery list, in bytes (`MAX_PATTERN_LEN`). */
export const MAX_PATTERN_BYTES = 128

/** An id as the glob matcher reads it: encode each id once and test it against every pattern. */
export const globText = (text: string) => ENC.encode(text)

/**
 * The router's discovery match for one pattern: `*`-only glob, ASCII case-insensitive (`glob_match` in the core
 * catalog), with a single backtrack point so it never blows up. The pattern is encoded once; call the result per id,
 * with the id from `globText`.
 */
export function compileGlob(pattern: string): (t: Uint8Array) => boolean {
  const lower = (c: number) => (c >= 65 && c <= 90 ? c + 32 : c)
  const p = ENC.encode(pattern)
  return (t) => {
    let pi = 0
    let ti = 0
    let star: [number, number] | null = null
    while (ti < t.length) {
      if (pi < p.length && p[pi] === 42) {
        pi++
        star = [pi, ti]
      } else if (pi < p.length && lower(p[pi]!) === lower(t[ti]!)) {
        pi++
        ti++
      } else if (star) {
        pi = star[0]
        ti = star[1] + 1
        star = [star[0], star[1] + 1]
      } else {
        return false
      }
    }
    for (; pi < p.length; pi++) if (p[pi] !== 42) return false
    return true
  }
}

export const globMatch = (pattern: string, text: string) => compileGlob(pattern)(globText(text))

/**
 * Why a model id can't go into a provider's Include list as typed (comma separated, each kept by the router as a
 * pattern), or null when it can.
 */
export function patternProblem(id: string, bytes: Uint8Array = globText(id)): string | null {
  if (bytes.length > MAX_PATTERN_BYTES) return "Too long"
  if (id.includes(",") || id.trim() !== id) return "Can't include"
  return null
}
