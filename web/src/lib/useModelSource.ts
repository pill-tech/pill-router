import { useCallback, useEffect, useRef, useState } from "react"
import { ApiError, errorMessage, get, post } from "../api/client"
import type { CatalogRefreshSummary, DirectoryModel, ModelDirectory, ModelSourceList, SourceModel, SourceState } from "../api/types"
import { listReason, refreshProblem, type Source } from "./modelSources"

export const sourcePath = (s: Pick<Source, "kind" | "id">) => `/api/model-sources/${s.kind}/${encodeURIComponent(s.id)}`

const byId = (a: SourceModel, b: SourceModel) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)

/**
 * A removed route takes a name given by hand with it, but the row keeps showing it: a search by that name would
 * otherwise lose the row, and with it the way back.
 */
const named = (was: SourceModel | undefined, now: SourceModel): SourceModel => (was?.display_name && !now.display_name ? { ...now, display_name: was.display_name } : now)

/** Why a refresh of a subscription brought nothing. `retry`: the request itself failed, so `Try again` stands beside it. */
interface Problem {
  reason: string
  retry: boolean
}

interface Load {
  key: string | null
  /** `unsupported`: the router has no such endpoint (an older one). */
  phase: "loading" | "ready" | "unsupported"
  list: ModelSourceList | null
  /** Added in this window but not on the list as read: they join it at the next search, so no row moves. */
  late: SourceModel[]
  /** Why the last refresh of a subscription brought nothing. */
  problem: Problem | null
}

/** How a read ended. Cut off by a newer one or the window closing, it showed nothing: `problem` is what it had found. */
interface ReadEnd {
  cut: boolean
  problem: Problem | null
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
  // The API whose list is being fetched anew.
  const renewing = useRef<string | null>(null)
  // The subscription refresh on screen while its accounts are being asked. Cut off by a late read, it still runs and the
  // list is read again after it, so until then the list isn't shown as ready. Any other read takes its place here.
  const refreshing = useRef<object | null>(null)
  // Answers that came in since the list was last asked for: that list may have been read before them.
  const since = useRef(new Map<string, SourceModel>())
  // Removed in this window, by source and id. An API's list has no row for one it doesn't name, so it is put back here.
  const kept = useRef(new Map<string, Map<string, SourceModel>>())
  const withKept = (from: string, models: readonly SourceModel[]) => {
    const held = new Set(models.map((m) => m.id))
    return [...models, ...[...(kept.current.get(from)?.values() ?? [])].flatMap((m) => (held.has(m.id) ? [] : [{ ...m, listed: false }]))].sort(byId)
  }

  /**
   * Reads the list. `found` is what an earlier refresh of it ran into, to show with it. `late` is for a change made at
   * another source that ended while this one is on screen: nobody here asked for it, so what is shown stays until the
   * list is in, and no row moves then.
   */
  const read = useCallback(async (how: "open" | "refresh" | "again" | "late", found: Problem | null = null): Promise<ReadEnd> => {
    const s = current.current
    if (!s) return SHOWN
    running.current?.abort()
    const ctl = new AbortController()
    running.current = ctl
    since.current = new Map()
    // A refresh that a late answer cuts off is asked for again, or pressing it would have done nothing.
    const anew = s.kind === "api_provider" && (how === "refresh" || (how === "late" && renewing.current === s.key))
    renewing.current = anew ? s.key : null
    if (how !== "late") refreshing.current = null
    setLoad((l) => (how === "open" || l.key !== s.key ? start(s.key) : how === "late" ? l : { ...l, phase: "loading", problem: null }))
    let problem = found
    try {
      if (how === "refresh" && s.kind === "subscription") {
        const mine = (refreshing.current = {})
        try {
          const reason = refreshProblem(await post<CatalogRefreshSummary>("/api/models/refresh", { source_kind: "subscription" }), s.accounts ?? [])
          problem = reason === null ? null : { reason, retry: false }
        } catch (e) {
          problem = { reason: listReason(errorMessage(e)), retry: true }
          throw e
        } finally {
          if (refreshing.current === mine) refreshing.current = null
        }
        if (ctl.signal.aborted) return { cut: true, problem }
      }
      const list = await get<ModelSourceList>(`${sourcePath(s)}/models${anew ? "?refresh=1" : ""}`, { signal: ctl.signal })
      if (ctl.signal.aborted) return { cut: true, problem }
      renewing.current = null
      const newer = since.current
      const held = new Set(list.models.map((m) => m.id))
      const models = list.models.map((m) => newer.get(m.id) ?? m)
      for (const m of newer.values()) if (!held.has(m.id) && m.state === "added") models.push(m)
      const all = withKept(s.key, models)
      const phase = refreshing.current ? "loading" : "ready"
      setLoad((l) => {
        if (how !== "late" || l.key !== s.key) return { key: s.key, phase: "ready", list: { ...list, models: all }, late: [], problem }
        const was = new Map(l.list?.models.map((m) => [m.id, m]))
        const waiting = new Set(l.late.map((m) => m.id))
        // An added row has its route's own name, or none.
        const rows = all.map((m) => (m.state === "added" ? m : named(was.get(m.id), m)))
        return { ...l, phase, list: { ...list, models: rows.filter((m) => !waiting.has(m.id)) }, late: rows.filter((m) => waiting.has(m.id)) }
      })
    } catch (e) {
      if (ctl.signal.aborted) return { cut: true, problem: e instanceof ApiError && e.kind === "aborted" ? problem : { reason: listReason(errorMessage(e)), retry: true } }
      renewing.current = null
      if (e instanceof ApiError && (e.status === 404 || e.status === 405)) {
        setLoad({ ...start(s.key), phase: "unsupported" })
        return SHOWN
      }
      const failed = { status: "failed" as const, message: errorMessage(e) }
      const phase = refreshing.current ? "loading" : "ready"
      // The list's own reason is the one shown now. What the refresh ran into is kept for when a late read brings the list.
      setLoad((l) => ({ ...l, phase, problem: problem ?? l.problem, list: { ...(l.list ?? { cached: false, truncated: false, models: withKept(s.key, []) }), list: failed } }))
    }
    return SHOWN
  }, [])

  useEffect(() => {
    if (key !== null) void read("open")
    return () => running.current?.abort()
  }, [key, read])

  /**
   * A model's name is one for the whole router: what a change at one source did to it is noted for the rows kept under
   * the others. It only counts while their own lists don't name the model; one that does says itself how it stands.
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
      rows.set(id, now.state === "available" ? { ...rest, state: "available" } : { ...rest, state: "elsewhere", route: now.route ?? id })
    }
  }, [])

  /** Puts a model as the router now has it in its place, while its source is on screen. */
  const settle = useCallback((from: string, model: SourceModel) => {
    settleKept(from, model.id, model)
    if (current.current?.key !== from) return
    since.current.set(model.id, model)
    setLoad((l) => {
      if (l.key !== from || !l.list) return l
      const place = (m: SourceModel) => (m.id !== model.id ? m : named(m, model))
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

const stated = (m: DirectoryModel, now: { state: SourceState; route?: string } | undefined): DirectoryModel => (now ? { ...m, state: now.state, route: now.route } : m)

/** Waits this long after the last key before asking. */
const TYPING_MS = 250

/** models.dev through the router, for one custom API. `query` null asks nothing. */
export function useDirectory(provider: string | null, query: { q: string } | { id: string } | null, wait = TYPING_MS) {
  const ask = provider === null || query === null ? null : `/api/model-directory?${new URLSearchParams({ provider, ...query })}`
  const [state, setState] = useState<{ ask: string; answer: ModelDirectory } | null>(null)
  const [turn, setTurn] = useState(0)
  // Changes made since models.dev was last asked: that answer may have been put together before them.
  const since = useRef(new Map<string, { state: SourceState; route?: string }>())
  const last = useRef<string | null>(null)
  last.current = state?.ask ?? null
  useEffect(() => {
    if (ask === null) return
    const ctl = new AbortController()
    // For the answer on screen, asked for again, nobody is typing.
    const t = setTimeout(() => {
      const newer: typeof since.current = new Map()
      since.current = newer
      get<ModelDirectory>(ask, { signal: ctl.signal }).then(
        (answer) => {
          if (!ctl.signal.aborted) setState({ ask, answer: { ...answer, models: answer.models.map((m) => stated(m, newer.get(m.id))) } })
        },
        (e: unknown) => {
          if (ctl.signal.aborted) return
          const missing = e instanceof ApiError && (e.status === 404 || e.status === 405)
          // Asked again without an answer, what it said before still stands.
          setState((s) => (missing ? { ask, answer: NOTHING } : s?.ask === ask ? s : { ask, answer: { ...NOTHING, status: "unreachable" } }))
        }
      )
    }, last.current === ask ? 0 : wait)
    return () => {
      clearTimeout(t)
      ctl.abort()
    }
  }, [ask, wait, turn])
  const settle = useCallback((id: string, now: { state: SourceState; route?: string }) => {
    since.current.set(id, now)
    setState((s) => {
      if (!s?.answer.models.some((m) => m.id === id)) return s
      return { ...s, answer: { ...s.answer, models: s.answer.models.map((m) => (m.id === id ? stated(m, now) : m)) } }
    })
  }, [])
  /** Asks the same again; the answer on screen stays until the new one is in. */
  const again = useCallback(() => setTurn((n) => n + 1), [])
  return { answer: ask !== null && state?.ask === ask ? state.answer : null, asking: ask !== null && state?.ask !== ask, settle, again }
}
