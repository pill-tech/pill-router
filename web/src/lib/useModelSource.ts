import { useCallback, useEffect, useRef, useState } from "react"
import { ApiError, errorMessage, get, post } from "../api/client"
import type { CatalogRefreshSummary, ModelDirectory, ModelSourceList, SourceModel, SourceState } from "../api/types"
import { listReason, refreshProblem, type Source } from "./modelSources"

export const sourcePath = (s: Pick<Source, "kind" | "id">) => `/api/model-sources/${s.kind}/${encodeURIComponent(s.id)}`

const byId = (a: SourceModel, b: SourceModel) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)

interface Load {
  key: string | null
  /** `unsupported`: the router has no such endpoint (an older one). */
  phase: "loading" | "ready" | "unsupported"
  list: ModelSourceList | null
  /** Added in this window but not on the list as read: they join it at the next search, so no row moves. */
  late: SourceModel[]
  /** Why the last refresh of a subscription brought nothing. */
  problem: string | null
}

/** How a read ended. Cut off by a newer one or the window closing, it showed nothing: `problem` is what it had found. */
interface ReadEnd {
  cut: boolean
  problem: string | null
}
const SHOWN: ReadEnd = { cut: false, problem: null }

const start = (key: string | null): Load => ({ key, phase: "loading", list: null, late: [], problem: null })

/** One source's models as the router lists them, with every change made here laid over them. */
export function useSourceModels(source: Source | null) {
  const key = source?.key ?? null
  const [load, setLoad] = useState<Load>(() => start(key))
  const current = useRef(source)
  current.current = source
  const running = useRef<AbortController | null>(null)
  // Answers that came in since the list was last asked for: that list may have been read before them.
  const since = useRef(new Map<string, SourceModel>())
  // Removed in this window, by source and id. An API's list has no row for one it doesn't name, so it is put back here.
  const kept = useRef(new Map<string, Map<string, SourceModel>>())
  const withKept = (from: string, models: readonly SourceModel[]) => {
    const held = new Set(models.map((m) => m.id))
    return [...models, ...[...(kept.current.get(from)?.values() ?? [])].flatMap((m) => (held.has(m.id) ? [] : [{ ...m, listed: false }]))].sort(byId)
  }

  /** Reads the list. `found` is what an earlier refresh of it ran into, to show with it. */
  const read = useCallback(async (how: "open" | "refresh" | "again", found: string | null = null): Promise<ReadEnd> => {
    const s = current.current
    if (!s) return SHOWN
    running.current?.abort()
    const ctl = new AbortController()
    running.current = ctl
    since.current = new Map()
    setLoad((l) => (how === "open" || l.key !== s.key ? start(s.key) : { ...l, phase: "loading", problem: null }))
    let problem = found
    try {
      if (how === "refresh" && s.kind === "subscription") {
        problem = refreshProblem(await post<CatalogRefreshSummary>("/api/models/refresh", { source_kind: "subscription" }), s.accounts ?? [])
        if (ctl.signal.aborted) return { cut: true, problem }
      }
      const list = await get<ModelSourceList>(`${sourcePath(s)}/models${how === "refresh" && s.kind === "api_provider" ? "?refresh=1" : ""}`, { signal: ctl.signal })
      if (ctl.signal.aborted) return { cut: true, problem }
      const newer = since.current
      const held = new Set(list.models.map((m) => m.id))
      const models = list.models.map((m) => newer.get(m.id) ?? m)
      for (const m of newer.values()) if (!held.has(m.id) && m.state === "added") models.push(m)
      setLoad({ key: s.key, phase: "ready", list: { ...list, models: withKept(s.key, models) }, late: [], problem })
    } catch (e) {
      if (ctl.signal.aborted) return { cut: true, problem: e instanceof ApiError && e.kind === "aborted" ? problem : listReason(errorMessage(e)) }
      if (e instanceof ApiError && (e.status === 404 || e.status === 405)) {
        setLoad({ ...start(s.key), phase: "unsupported" })
        return SHOWN
      }
      const failed = { status: "failed" as const, message: errorMessage(e) }
      setLoad((l) => ({ ...l, phase: "ready", list: { ...(l.list ?? { cached: false, truncated: false, models: withKept(s.key, []) }), list: failed } }))
    }
    return SHOWN
  }, [])

  useEffect(() => {
    if (key !== null) void read("open")
    return () => running.current?.abort()
  }, [key, read])

  /**
   * A model's name is one for the whole router: what a change at one source did to it holds for the rows kept under the
   * others. Their own lists don't name it, so nothing else would tell them.
   */
  const settleKept = useCallback((from: string, id: string, now: { state: SourceState; route?: string }) => {
    for (const [at, rows] of kept.current) {
      const was = rows.get(id)
      if (!was) continue
      if (at === from && now.state === "added") {
        rows.delete(id)
        continue
      }
      const { route: _, ...rest } = was
      const next: SourceModel = now.state === "available" ? { ...rest, state: "available" } : { ...rest, state: "elsewhere", route: now.route ?? id }
      rows.set(id, next)
      // The answer came after the window moved on to this source.
      if (at !== from) setLoad((l) => (l.key === at && l.list ? { ...l, list: { ...l.list, models: l.list.models.map((m) => (m.id === id ? { ...next, listed: m.listed } : m)) } } : l))
    }
  }, [])

  /**
   * Puts a model as the router now has it in its place. A removed route takes a name given by hand with it, but the row
   * keeps showing it: a search by that name would otherwise lose the row, and with it the way back.
   */
  const settle = useCallback((from: string, model: SourceModel) => {
    settleKept(from, model.id, model)
    if (current.current?.key !== from) return
    since.current.set(model.id, model)
    setLoad((l) => {
      if (l.key !== from || !l.list) return l
      const place = (m: SourceModel) => (m.id !== model.id ? m : m.display_name && !model.display_name ? { ...model, display_name: m.display_name } : model)
      if (l.list.models.some((m) => m.id === model.id)) return { ...l, list: { ...l.list, models: l.list.models.map(place) } }
      return { ...l, late: l.late.some((m) => m.id === model.id) ? l.late.map(place) : [...l.late, model] }
    })
  }, [settleKept])

  /** Keeps a model just removed on the list until the window closes, so it can be added back. */
  const keep = useCallback((from: string, model: SourceModel) => {
    const mine = kept.current.get(from) ?? new Map<string, SourceModel>()
    kept.current.set(from, mine.set(model.id, model))
  }, [])

  const mergeLate = useCallback(() => {
    setLoad((l) => (l.late.length === 0 || !l.list ? l : { ...l, late: [], list: { ...l.list, models: [...l.list.models, ...l.late].sort(byId) } }))
  }, [])

  return { ...(load.key === key ? load : start(key)), read, settle, settleKept, keep, mergeLate }
}

/** What models.dev knows is off, or nothing at all, when this router has no lookup. */
const NOTHING: ModelDirectory = { status: "off", exact: false, models: [] }

/** Waits this long after the last key before asking. */
const TYPING_MS = 250

/** models.dev through the router, for one custom API. `query` null asks nothing. */
export function useDirectory(provider: string | null, query: { q: string } | { id: string } | null, wait = TYPING_MS) {
  const ask = provider === null || query === null ? null : `/api/model-directory?${new URLSearchParams({ provider, ...query })}`
  const [state, setState] = useState<{ ask: string; answer: ModelDirectory } | null>(null)
  useEffect(() => {
    if (ask === null) return
    const ctl = new AbortController()
    const t = setTimeout(() => {
      get<ModelDirectory>(ask, { signal: ctl.signal }).then(
        (answer) => {
          if (!ctl.signal.aborted) setState({ ask, answer })
        },
        (e: unknown) => {
          if (ctl.signal.aborted) return
          const missing = e instanceof ApiError && (e.status === 404 || e.status === 405)
          setState({ ask, answer: missing ? NOTHING : { ...NOTHING, status: "unreachable" } })
        }
      )
    }, wait)
    return () => {
      clearTimeout(t)
      ctl.abort()
    }
  }, [ask, wait])
  const settle = useCallback((id: string, now: { state: SourceState; route?: string }) => {
    setState((s) => {
      if (!s?.answer.models.some((m) => m.id === id)) return s
      const models = s.answer.models.map((m) => (m.id === id ? { ...m, state: now.state, route: now.route } : m))
      return { ...s, answer: { ...s.answer, models } }
    })
  }, [])
  return { answer: ask !== null && state?.ask === ask ? state.answer : null, asking: ask !== null && state?.ask !== ask, settle }
}
