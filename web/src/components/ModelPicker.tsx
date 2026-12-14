import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from "react"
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
  // Refresh asks again once, and only for the API it was pressed on, however the browsed API changes later.
  const [tick, setTick] = useState(0)
  const refreshFor = useRef<string | null>(null)
  const id = browse?.id
  // The list is one tab stop: arrow keys, Home and End move within it.
  const [active, setActive] = useState(0)
  const listRef = useRef<HTMLUListElement>(null)

  useEffect(() => {
    if (!id) return
    const refresh = refreshFor.current === id
    const ctl = new AbortController()
    // Spent once its answer lands; a cancelled ask keeps it for the next one.
    const settle = () => {
      if (refresh && refreshFor.current === id) refreshFor.current = null
    }
    setLoad({ state: "loading" })
    loadProviderModels(id, refresh, ctl.signal).then(
      (l) => {
        if (ctl.signal.aborted) return
        settle()
        setLoad(l)
      },
      (e: unknown) => {
        if (ctl.signal.aborted) return
        settle()
        setLoad({ state: "failed", message: failureWords(e) })
      }
    )
    return () => ctl.abort()
  }, [id, tick])

  const matches = useMemo(() => (load.state === "ready" ? filterModels(load.models, query) : []), [load, query])
  useEffect(() => setActive(0), [matches])
  if (!browse) return null
  const name = browse.name || browse.id
  const shown = matches.slice(0, PICKER_LIMIT)
  const current = Math.min(active, Math.max(shown.length - 1, 0))
  const moveTo = (i: number) => {
    const next = Math.max(0, Math.min(i, shown.length - 1))
    setActive(next)
    listRef.current?.querySelectorAll<HTMLButtonElement>(".mp-item")[next]?.focus()
  }
  const onListKey = (e: KeyboardEvent<HTMLUListElement>) => {
    const keys: Record<string, number> = { ArrowDown: current + 1, ArrowUp: current - 1, Home: 0, End: shown.length - 1 }
    const to = keys[e.key]
    if (to === undefined) return
    e.preventDefault()
    moveTo(to)
  }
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
            }}
          />
        ) : null}
        <Input
          className="mp-search"
          type="search"
          value={query}
          onValueChange={(v) => setQuery(v)}
          // Enter in the search must never submit the dialog's form.
          onKeyDown={(e: KeyboardEvent<HTMLInputElement>) => {
            if (e.key === "Enter") e.preventDefault()
          }}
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
          onClick={() => {
            refreshFor.current = browse.id
            setTick((t) => t + 1)
          }}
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
        <ul className="mp-list" aria-label={`${name} models`} ref={listRef} onKeyDown={onListKey}>
          {shown.map((m, i) => {
            const added = taken(browse, m.id)
            return (
              <li key={m.id}>
                <button
                  type="button"
                  className="mp-item"
                  aria-pressed={picked === m.id}
                  tabIndex={i === current ? 0 : -1}
                  onFocus={() => setActive(i)}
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
