import { useEffect, useMemo, useState } from "react"
import { Input } from "@ui-sdk/react/input"
import { ApiError, get } from "../api/client"
import type { ApiProvider, ProviderModel, ProviderModelsResponse } from "../api/types"
import { Button, Pick } from "./ui"
import { Icon } from "./Icon"

/** Most models shown at once; the search narrows the rest. */
export const PICKER_LIMIT = 80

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

type Load =
  | { state: "loading" }
  | { state: "ready"; models: ProviderModel[]; truncated: boolean }
  | { state: "unsupported" }
  | { state: "failed"; message: string }

/** `GET /api/providers/{id}/models`. A router without the endpoint (404/405) or a reply without a list is "unsupported". */
export async function loadProviderModels(id: string, refresh: boolean, signal?: AbortSignal): Promise<Load> {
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
 * Browse one custom API's models: search, refresh and click to use one. Typing a model name by hand
 * never depends on it, so every failure is a quiet note.
 */
export function ModelPicker({
  providers,
  picked,
  taken,
  onPick,
}: {
  /** The custom APIs this route uses; with more than one, a picker chooses whose list to browse. */
  providers: ApiProvider[]
  /** The model id last used from the list, marked in it. */
  picked: string | null
  /** Model ids that already have a route here. */
  taken: (provider: ApiProvider, id: string) => boolean
  onPick: (provider: ApiProvider, m: ProviderModel) => void
}) {
  const [browseId, setBrowseId] = useState<string | null>(providers[0]?.id ?? null)
  const browse = providers.find((p) => p.id === browseId) ?? providers[0]
  const [load, setLoad] = useState<Load>({ state: "loading" })
  const [query, setQuery] = useState("")
  const [tick, setTick] = useState<{ n: number; refresh: boolean }>({ n: 0, refresh: false })
  const id = browse?.id

  useEffect(() => {
    if (!id) return
    const ctl = new AbortController()
    setLoad({ state: "loading" })
    loadProviderModels(id, tick.refresh, ctl.signal).then(
      (l) => {
        if (!ctl.signal.aborted) setLoad(l)
      },
      (e: unknown) => {
        if (ctl.signal.aborted) return
        const words = e instanceof ApiError && e.status === 0 ? "Can't reach the router." : "Couldn't load its models."
        setLoad({ state: "failed", message: words })
      }
    )
    return () => ctl.abort()
  }, [id, tick])

  const matches = useMemo(() => (load.state === "ready" ? filterModels(load.models, query) : []), [load, query])
  if (!browse) return null
  const name = browse.name || browse.id
  const shown = matches.slice(0, PICKER_LIMIT)
  const total = load.state === "ready" ? load.models.length : 0
  const count =
    load.state !== "ready"
      ? null
      : total === 0
        ? null
        : matches.length === 0
          ? "No matches"
          : matches.length > shown.length
            ? `Showing ${shown.length} of ${matches.length}. Type to narrow.`
            : query.trim()
              ? `${matches.length} ${matches.length === 1 ? "match" : "matches"}`
              : `${total} ${total === 1 ? "model" : "models"}`

  return (
    <div className="mp" role="group" aria-label={`Models from ${name}`}>
      <div className="mp-bar">
        {providers.length > 1 ? (
          <Pick
            label="Browse models from"
            size="sm"
            value={browse.id}
            items={providers.map((p) => ({ value: p.id, label: p.name || p.id }))}
            onChange={(v) => {
              setBrowseId(v)
              setQuery("")
              setTick({ n: 0, refresh: false })
            }}
          />
        ) : null}
        <Input
          className="mp-search"
          type="search"
          value={query}
          onValueChange={(v) => setQuery(v)}
          placeholder={`Search ${name} models…`}
          aria-label={`Search ${name} models`}
          autoComplete="off"
          spellCheck={false}
          disabled={load.state !== "ready" || total === 0}
        />
        <Button
          className="btn btn-sm btn-ghost"
          aria-label={`Refresh models from ${name}`}
          disabled={load.state === "loading"}
          onClick={() => setTick((t) => ({ n: t.n + 1, refresh: true }))}
        >
          <Icon name="refresh" size="sm" />
          Refresh
        </Button>
      </div>
      <p className="mp-note" aria-live="polite">
        {load.state === "loading"
          ? `Loading ${name} models…`
          : load.state === "unsupported"
            ? "This router can't list models yet. Type the model name above."
            : load.state === "failed"
              ? `${load.message} Type the model name above, or refresh.`
              : total === 0
                ? `${name} lists no models. Type the model name above.`
                : count}
      </p>
      {shown.length > 0 ? (
        <ul className="mp-list" aria-label={`${name} models`}>
          {shown.map((m) => {
            const added = taken(browse, m.id)
            const current = picked === m.id
            return (
              <li key={m.id}>
                <button
                  type="button"
                  className="mp-item"
                  aria-pressed={current}
                  onClick={() => onPick(browse, m)}
                >
                  <span className="mono" translate="no">
                    {m.id}
                  </span>
                  {m.display_name ? <span className="mu">{m.display_name}</span> : null}
                  {added ? <span className="tag tag-mu">Added</span> : null}
                  {m.image_generation ? <span className="tag tag-mu">Image</span> : null}
                </button>
              </li>
            )
          })}
        </ul>
      ) : null}
    </div>
  )
}
