import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type RefObject } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle } from "@ui-sdk/react/dialog"
import { Input } from "@ui-sdk/react/input"
import { Toggle } from "@ui-sdk/react/toggle"
import { errorMessage } from "../api/client"
import type { ApiProvider, ProviderModel } from "../api/types"
import { CAPABILITIES, failureWords, filterModels, hasCapability, loadProviderModels, type Capability, type ModelLoad } from "../lib/providerModels"
import { Link } from "../lib/router"
import { Button } from "./ui"
import { Icon } from "./Icon"

/** A model picked from one custom API's list. */
export interface ModelPick {
  provider: ApiProvider
  model: ProviderModel
}

/** What adding the picks did: the models that failed stay picked, with why. */
export interface AddOutcome {
  failed: Array<{ model: string; message: string }>
}

/** Why a model can't be picked (shown as its tag, like "Routed"), or null when it can. */
export type Unavailable = (p: ApiProvider, id: string) => string | null

export interface ModelRow {
  key: string
  provider: ApiProvider
  model: ProviderModel
  /** Why it can't be picked, or null. */
  tag: string | null
}

export const pickKey = (provider: string, model: string) => `${provider}\n${model}`

const byId = (a: ModelRow, b: ModelRow) => (a.model.id < b.model.id ? -1 : a.model.id > b.model.id ? 1 : 0)

/**
 * The rows the list shows: each chosen API's loaded models that match every search word and every capability.
 * With more than one API they interleave by id (a stable sort, so the same id keeps the APIs' order).
 */
export function buildRows(
  providers: ApiProvider[],
  loads: Readonly<Record<string, ModelLoad | undefined>>,
  chosen: readonly string[],
  query: string,
  caps: readonly Capability[],
  unavailable: Unavailable
): ModelRow[] {
  const rows: ModelRow[] = []
  let sources = 0
  for (const p of providers) {
    const l = loads[p.id]
    if (!chosen.includes(p.id) || l?.state !== "ready") continue
    sources++
    for (const m of filterModels(l.models, query)) {
      if (!caps.every((c) => hasCapability(m, c))) continue
      rows.push({ key: pickKey(p.id, m.id), provider: p, model: m, tag: unavailable(p, m.id) })
    }
  }
  return sources > 1 ? rows.sort(byId) : rows
}

/** The capabilities at least one loaded model of a chosen API has; a filter nothing could match is left out. */
export function offeredCapabilities(loads: Readonly<Record<string, ModelLoad | undefined>>, chosen: readonly string[]): Capability[] {
  return CAPABILITIES.filter((c) =>
    chosen.some((id) => {
      const l = loads[id]
      return l?.state === "ready" && l.models.some(c.has)
    })
  ).map((c) => c.value)
}

/**
 * The picks that would be added now: from a chosen API, and still pickable. A model that became routed since it
 * was picked (another tab, a reload) drops out of both the count and the add.
 */
export function livePicks(picked: ReadonlyMap<string, ModelPick>, chosen: readonly string[], unavailable: Unavailable): ModelPick[] {
  return [...picked.values()].filter((p) => chosen.includes(p.provider.id) && unavailable(p.provider, p.model.id) === null)
}

/**
 * The picks left after an add: the ones that failed, and the ones that weren't sent (picked from an API hidden from
 * view at the time), so hiding an API never loses its picks.
 */
export function picksAfterAdd(picked: ReadonlyMap<string, ModelPick>, sent: readonly ModelPick[], failed: AddOutcome["failed"]): Map<string, ModelPick> {
  const bad = new Set(failed.map((f) => f.model))
  const sentKeys = new Set(sent.map((p) => pickKey(p.provider.id, p.model.id)))
  return new Map([...picked].filter(([k, p]) => !sentKeys.has(k) || bad.has(p.model.id)))
}

/** Where a list key moves the active row, or null for a key the list doesn't move on. */
export function moveActive(active: number, count: number, key: string, page = 10): number | null {
  if (count === 0) return null
  const last = count - 1
  const at = Math.max(0, Math.min(active, last))
  switch (key) {
    case "ArrowDown":
      return Math.min(at + 1, last)
    case "ArrowUp":
      return Math.max(at - 1, 0)
    case "Home":
      return 0
    case "End":
      return last
    case "PageDown":
      return Math.min(at + page, last)
    case "PageUp":
      return Math.max(at - page, 0)
    default:
      return null
  }
}

/** Picks `row`, or unpicks it if picked. A row that can't be picked never changes. */
export function togglePick(picked: ReadonlyMap<string, ModelPick>, row: ModelRow): Map<string, ModelPick> {
  const next = new Map(picked)
  if (row.tag) return next
  if (next.has(row.key)) next.delete(row.key)
  else next.set(row.key, { provider: row.provider, model: row.model })
  return next
}

/** The rows a scrolled list renders: what's in view plus `overscan` either side. */
export function rowWindow(scrollTop: number, viewport: number, rowHeight: number, count: number, overscan = 8): [number, number] {
  if (count === 0 || rowHeight <= 0) return [0, 0]
  const first = Math.floor(Math.max(0, scrollTop) / rowHeight)
  const seen = Math.ceil(Math.max(viewport, rowHeight) / rowHeight)
  return [Math.max(0, first - overscan), Math.min(count, first + seen + 1 + overscan)]
}

/** Whether focus arriving on the list came from the keyboard (or script after a key), so it may scroll the list. */
export function revealsOnFocus(el: { matches(selectors: string): boolean }): boolean {
  try {
    return el.matches(":focus-visible")
  } catch {
    return false
  }
}

const selectedText = () => (typeof window === "undefined" ? "" : (window.getSelection()?.toString() ?? ""))

/** A press made a text selection of its own (dragging across an id to copy it), so its click is not a pick. */
export const pressSelectedText = (atPress: string, atClick: string) => atClick !== "" && atClick !== atPress

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`

/** Before the list has a size of its own (or in tests), it renders this many pixels of rows. */
const FALLBACK_VIEWPORT = 480
const FALLBACK_ROW = 52

type AddFn = (picks: ModelPick[], progress: (done: number, total: number) => void) => AddOutcome | Promise<AddOutcome>

/**
 * Search, filter and pick models from one or more custom APIs' live lists, then hand the picks to `onAdd`.
 * Every list loads on its own, so one API failing never blocks the others. While `onAdd` runs the dialog can't be
 * dismissed, so a batch never half-finishes out of sight.
 */
export function AddModelsDialog({
  open,
  onOpenChange,
  title,
  providers,
  initial,
  unavailable,
  addedLabel = "Added",
  blocked = null,
  note = null,
  actionLabel = (n) => (n > 0 ? `Add ${plural(n, "model")}` : "Add models"),
  onAdd,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  title: string
  /** The custom APIs to browse. */
  providers: ApiProvider[]
  /** The APIs chosen when it opens; left out, all of them. */
  initial?: readonly string[] | null
  unavailable: Unavailable
  /** The tag of a model added in this dialog, until `unavailable` catches up. */
  addedLabel?: string
  /** Why nothing can be added right now, shown as a note; null when adding is open. */
  blocked?: string | null
  /** A note shown above the list. */
  note?: string | null
  actionLabel?: (n: number) => string
  onAdd: AddFn
}) {
  const searchRef = useRef<HTMLInputElement>(null)
  const [busy, setBusy] = useState(false)
  // Each open is its own session: a late answer from an earlier one never closes a dialog opened since.
  const session = useRef(0)
  const wasOpen = useRef(false)
  if (open && !wasOpen.current) session.current++
  wasOpen.current = open
  const openRef = useRef(open)
  openRef.current = open
  const done = useCallback(
    (from: number) => {
      if (from === session.current && openRef.current) onOpenChange(false)
    },
    [onOpenChange]
  )
  useEffect(() => {
    if (!open) setBusy(false)
  }, [open])
  return (
    <Dialog open={open} onOpenChange={onOpenChange} dismissible={!busy}>
      <DialogBackdrop />
      <DialogContent className="am" initialFocus={() => searchRef.current}>
        <AddModelsBody
          session={session.current}
          title={title}
          providers={providers}
          initial={initial}
          unavailable={unavailable}
          addedLabel={addedLabel}
          blocked={blocked}
          note={note}
          actionLabel={actionLabel}
          onAdd={onAdd}
          onDone={done}
          busy={busy}
          onBusy={setBusy}
          searchRef={searchRef}
        />
      </DialogContent>
    </Dialog>
  )
}

/** The dialog's inside: mounted on open, so every open starts fresh and closing cancels its loads. */
function AddModelsBody({
  session,
  title,
  providers,
  initial,
  unavailable,
  addedLabel,
  blocked,
  note,
  actionLabel,
  onAdd,
  onDone,
  busy,
  onBusy,
  searchRef,
}: {
  session: number
  title: string
  providers: ApiProvider[]
  initial?: readonly string[] | null
  unavailable: Unavailable
  addedLabel: string
  blocked: string | null
  note: string | null
  actionLabel: (n: number) => string
  onAdd: AddFn
  onDone: (session: number) => void
  busy: boolean
  onBusy: (busy: boolean) => void
  searchRef: RefObject<HTMLInputElement | null>
}) {
  const uid = useId()
  const listId = `${uid}-list`
  const [mySession] = useState(session)
  const [chosen, setChosen] = useState<string[]>(() => {
    const known = (initial ?? []).filter((id) => providers.some((p) => p.id === id))
    return known.length ? known : providers.map((p) => p.id)
  })
  const [loads, setLoads] = useState<Record<string, ModelLoad>>({})
  const [query, setQuery] = useState("")
  const [caps, setCaps] = useState<Capability[]>([])
  const [picked, setPicked] = useState<Map<string, ModelPick>>(() => new Map())
  // Model ids added in this dialog: the router's lists catch up after it reloads.
  const [added, setAdded] = useState<Set<string>>(() => new Set())
  const [failed, setFailed] = useState<AddOutcome["failed"]>([])
  const [error, setError] = useState<string | null>(null)
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null)
  const [active, setActive] = useState(0)
  const controllers = useRef(new Map<string, AbortController>())

  const load = useCallback((id: string, refresh: boolean) => {
    controllers.current.get(id)?.abort()
    const ctl = new AbortController()
    controllers.current.set(id, ctl)
    setLoads((l) => ({ ...l, [id]: { state: "loading" } }))
    loadProviderModels(id, refresh, ctl.signal).then(
      (r) => {
        if (!ctl.signal.aborted) setLoads((l) => ({ ...l, [id]: r }))
      },
      (e: unknown) => {
        if (!ctl.signal.aborted) setLoads((l) => ({ ...l, [id]: { state: "failed", message: failureWords(e) } }))
      }
    )
  }, [])
  useEffect(() => {
    for (const id of chosen) if (!loads[id]) load(id, false)
  }, [chosen, loads, load])
  useEffect(() => {
    const all = controllers.current
    return () => all.forEach((c) => c.abort())
  }, [])

  const isUnavailable = useCallback<Unavailable>((p, id) => (added.has(id) ? addedLabel : unavailable(p, id)), [added, addedLabel, unavailable])
  const offered = useMemo(() => offeredCapabilities(loads, chosen), [loads, chosen])
  const activeCaps = useMemo(() => caps.filter((c) => offered.includes(c)), [caps, offered])
  const rows = useMemo(() => buildRows(providers, loads, chosen, query, activeCaps, isUnavailable), [providers, loads, chosen, query, activeCaps, isUnavailable])
  const total = useMemo(
    () => chosen.reduce((n, id) => (loads[id]?.state === "ready" ? n + (loads[id] as { models: unknown[] }).models.length : n), 0),
    [chosen, loads]
  )
  // Only picks still in a chosen API and still pickable count; hiding an API keeps its picks for when it's back.
  const picks = useMemo(() => livePicks(picked, chosen, isUnavailable), [picked, chosen, isUnavailable])
  const multi = providers.length > 1

  const toggleRow = (row: ModelRow | undefined) => {
    if (!row || row.tag || busy) return
    setPicked((s) => togglePick(s, row))
    setFailed([])
    setError(null)
  }
  const submit = async () => {
    if (busy || blocked || picks.length === 0) return
    const sent = picks
    onBusy(true)
    setFailed([])
    setError(null)
    setProgress({ done: 0, total: sent.length })
    try {
      const out = await onAdd(sent, (d, t) => setProgress({ done: d, total: t }))
      const bad = new Set(out.failed.map((f) => f.model))
      if (bad.size === 0) {
        onDone(mySession)
        return
      }
      setAdded((a) => new Set([...a, ...sent.filter((p) => !bad.has(p.model.id)).map((p) => p.model.id)]))
      setPicked((s) => picksAfterAdd(s, sent, out.failed))
      setFailed(out.failed)
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      onBusy(false)
      setProgress(null)
    }
  }

  const notes = chosen.flatMap((id) => {
    const p = providers.find((x) => x.id === id)
    const l = loads[id]
    if (!p || !l) return []
    const name = p.name || p.id
    if (l.state === "loading") return [{ id, text: `Loading ${name}…` }]
    if (l.state === "unsupported") return [{ id, text: `${name} can't list its models here.` }]
    if (l.state === "failed") return [{ id, text: `${name}: ${l.message}` }]
    if (l.models.length === 0) return [{ id, text: `${name} lists no models.` }]
    if (l.truncated) return [{ id, text: `Showing the first ${l.models.length.toLocaleString()} ${name} models.` }]
    return []
  })
  const anyReady = chosen.some((id) => loads[id]?.state === "ready")
  const filtered = query.trim() !== "" || activeCaps.length > 0
  const countText = !anyReady || total === 0 ? null : filtered ? `${rows.length.toLocaleString()} of ${total.toLocaleString()}` : plural(total, "model")
  const label = progress ? `Adding ${Math.min(progress.done + 1, progress.total).toLocaleString()} of ${progress.total.toLocaleString()}…` : actionLabel(picks.length)

  return (
    <>
      <div className="dlg-head">
        <div>
          <DialogTitle>{title}</DialogTitle>
        </div>
      </div>
      <Input
        ref={searchRef}
        className="am-search"
        type="search"
        value={query}
        onValueChange={(v) => {
          setQuery(v)
          setActive(0)
        }}
        onKeyDown={(e: KeyboardEvent<HTMLInputElement>) => {
          if (e.key === "ArrowDown" && rows.length > 0) {
            e.preventDefault()
            document.getElementById(listId)?.focus()
          } else if (e.key === "Enter") {
            e.preventDefault()
            void submit()
          }
        }}
        placeholder="Search models…"
        aria-label="Search models"
        aria-controls={listId}
        autoComplete="off"
        spellCheck={false}
      />
      {providers.length === 0 ? (
        <div className="nr-none">
          <p className="mu">No custom APIs yet.</p>
          <Link className="btn btn-sm" to="/accounts">
            Add one in Accounts
          </Link>
        </div>
      ) : (
        <div className="am-filters">
          <div className="am-provs" role="group" aria-label="Custom APIs">
            {providers.map((p) => {
              const name = p.name || p.id
              const l = chosen.includes(p.id) ? loads[p.id] : undefined
              const n = l?.state === "ready" ? l.models.length : null
              return (
                <span key={p.id} className="am-prov">
                  {multi ? (
                    <Toggle
                      pressed={chosen.includes(p.id)}
                      aria-label={name}
                      onPressedChange={(on) => {
                        setChosen((c) => (on ? providers.map((x) => x.id).filter((id) => id === p.id || c.includes(id)) : c.filter((x) => x !== p.id)))
                        setActive(0)
                      }}
                    >
                      {name}
                      {n === null ? null : <span className="am-n">{n.toLocaleString()}</span>}
                    </Toggle>
                  ) : (
                    <span className="am-prov-name">{name}</span>
                  )}
                  <Button
                    className="btn btn-sm btn-ghost btn-icon"
                    aria-label={`Refresh models from ${name}`}
                    title={`Refresh models from ${name}`}
                    disabled={!chosen.includes(p.id) || l?.state === "loading"}
                    onClick={() => load(p.id, true)}
                  >
                    <Icon name="refresh" size="sm" />
                  </Button>
                </span>
              )
            })}
          </div>
          {offered.length > 0 ? (
            <div className="am-caps" role="group" aria-label="Capabilities">
              {CAPABILITIES.filter((c) => offered.includes(c.value)).map((c) => (
                <Toggle
                  key={c.value}
                  pressed={caps.includes(c.value)}
                  onPressedChange={(on) => {
                    setCaps((cs) => (on ? [...cs, c.value] : cs.filter((x) => x !== c.value)))
                    setActive(0)
                  }}
                >
                  {c.label}
                </Toggle>
              ))}
            </div>
          ) : null}
        </div>
      )}
      {blocked || note || notes.length > 0 ? (
        <ul className="am-notes" aria-live="polite">
          {blocked ? <li>{blocked}</li> : null}
          {note ? <li>{note}</li> : null}
          {notes.map((n) => (
            <li key={n.id}>{n.text}</li>
          ))}
        </ul>
      ) : null}
      <p className="sr-only" aria-live="polite">
        {progress ? label : ""}
      </p>
      <div className="am-meta" aria-live="polite">
        {countText ? <span>{countText}</span> : null}
        {picks.length > 0 ? (
          <>
            <span>{picks.length.toLocaleString()} selected</span>
            <Button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => setPicked(new Map())}>
              Clear
            </Button>
          </>
        ) : null}
      </div>
      <ModelList
        id={listId}
        rows={rows}
        picked={picked}
        active={active}
        multi={multi}
        resetKey={`${query}\n${chosen.join(",")}\n${activeCaps.join(",")}`}
        empty={providers.length === 0 ? null : chosen.length === 0 ? "Choose a custom API." : anyReady && total > 0 ? "No matches." : null}
        onActive={setActive}
        onToggle={toggleRow}
        onSubmit={() => void submit()}
        onSearch={(typed) => {
          if (typed !== null) {
            setQuery((q) => q + typed)
            setActive(0)
          }
          searchRef.current?.focus()
        }}
      />
      {failed.length > 0 || error ? (
        <div className="am-failed" role="alert">
          {error ? <p className="inline-err">{error}</p> : null}
          {failed.length > 0 ? (
            <>
              <p className="inline-err">Couldn't add {plural(failed.length, "model")}:</p>
              <ul>
                {failed.map((f) => (
                  <li key={f.model}>
                    <span className="mono" translate="no">
                      {f.model}
                    </span>
                    <span className="mu">{f.message}</span>
                  </li>
                ))}
              </ul>
            </>
          ) : null}
        </div>
      ) : null}
      <div className="dlg-actions">
        <Button
          className="btn btn-inv"
          disabled={picks.length === 0 || busy || !!blocked}
          // Keeps focus on the button while it reads "Adding N of M…", so it isn't dropped to the page.
          focusableWhenDisabled={busy}
          onClick={() => void submit()}
        >
          {label}
        </Button>
        <DialogClose className="btn btn-ghost" disabled={busy}>
          Cancel
        </DialogClose>
      </div>
    </>
  )
}

/**
 * The model list: one tab stop, an ARIA listbox that only renders the rows in view, so thousands scroll smoothly.
 * Arrows, Page Up/Down, Home and End move the active row; Space picks it; Enter adds the picks.
 */
function ModelList({
  id,
  rows,
  picked,
  active,
  multi,
  empty,
  resetKey,
  onActive,
  onToggle,
  onSubmit,
  onSearch,
}: {
  id: string
  rows: ModelRow[]
  picked: ReadonlyMap<string, ModelPick>
  active: number
  multi: boolean
  empty: string | null
  /** Changes when the person changes what the list shows, which scrolls it back to the top. */
  resetKey: string
  onActive: (i: number) => void
  onToggle: (row: ModelRow | undefined) => void
  onSubmit: () => void
  /** Typing in the list goes to the search; null just moves there. */
  onSearch: (typed: string | null) => void
}) {
  const ref = useRef<HTMLDivElement>(null)
  // The text selected when a press began: a press that selects text (to copy an id) is not a pick.
  const selectedAtPress = useRef("")
  const [scrollTop, setScrollTop] = useState(0)
  const [viewport, setViewport] = useState(0)
  const [rowHeight, setRowHeight] = useState(FALLBACK_ROW)
  const count = rows.length
  const current = Math.max(0, Math.min(active, count - 1))

  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    const measure = () => {
      const h = parseFloat(getComputedStyle(el).getPropertyValue("--am-row"))
      setRowHeight(h > 0 ? h : FALLBACK_ROW)
      setViewport(el.clientHeight)
    }
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  // A new search or filter starts from the top; a reload of the same view keeps its place.
  useLayoutEffect(() => {
    if (ref.current) ref.current.scrollTop = 0
    setScrollTop(0)
  }, [resetKey])

  const view = viewport > 0 ? viewport : FALLBACK_VIEWPORT
  const [start, end] = rowWindow(scrollTop, view, rowHeight, count)
  const shown: number[] = []
  for (let i = start; i < end; i++) shown.push(i)
  // The active row stays in the page, so aria-activedescendant always points at a real row.
  if (count > 0 && (current < start || current >= end)) shown.push(current)
  const optId = (i: number) => `${id}-opt-${i}`

  const reveal = (i: number) => {
    const el = ref.current
    if (!el) return
    const top = i * rowHeight
    let next = el.scrollTop
    if (top < next) next = top
    else if (top + rowHeight > next + view) next = top + rowHeight - view
    if (next !== el.scrollTop) {
      el.scrollTop = next
      setScrollTop(next)
    }
  }
  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.altKey || e.ctrlKey || e.metaKey) return
    if (e.key === "ArrowUp" && current === 0) {
      e.preventDefault()
      onSearch(null)
      return
    }
    const to = moveActive(current, count, e.key, Math.max(1, Math.floor(view / rowHeight) - 1))
    if (to !== null) {
      e.preventDefault()
      onActive(to)
      reveal(to)
    } else if (e.key === " ") {
      e.preventDefault()
      onToggle(rows[current])
    } else if (e.key === "Enter") {
      e.preventDefault()
      onSubmit()
    } else if (e.key.length === 1 && e.key.trim()) {
      e.preventDefault()
      onSearch(e.key)
    }
  }

  const blank = count === 0
  return (
    <div
      id={id}
      ref={ref}
      className={blank ? "am-list am-list-empty" : "am-list"}
      role={blank ? undefined : "listbox"}
      aria-label={blank ? undefined : "Models"}
      aria-multiselectable={blank ? undefined : true}
      aria-activedescendant={blank ? undefined : optId(current)}
      tabIndex={blank ? undefined : 0}
      onKeyDown={blank ? undefined : onKey}
      // Arriving by keyboard shows the active row wherever the list was scrolled. A tap or click focuses the list
      // too (on touch, after pointerup), and must never scroll it out from under the finger.
      onFocus={blank ? undefined : (e) => (revealsOnFocus(e.currentTarget) ? reveal(current) : undefined)}
      onPointerDown={() => {
        selectedAtPress.current = selectedText()
      }}
      onScroll={(e) => setScrollTop(e.currentTarget.scrollTop)}
    >
      {blank ? (
        empty ? (
          <p className="am-empty">{empty}</p>
        ) : null
      ) : (
        <div className="am-space" style={{ height: count * rowHeight }}>
          {shown.map((i) => {
            const row = rows[i]!
            const on = picked.has(row.key)
            const m = row.model
            const sub = [
              m.display_name && m.display_name !== m.id ? m.display_name : null,
              multi ? row.provider.name || row.provider.id : null,
              m.image_generation ? "Image generation" : null,
              m.efforts?.length ? "Reasoning" : null,
            ].filter(Boolean)
            return (
              <div
                key={row.key}
                id={optId(i)}
                role="option"
                className="am-opt"
                aria-label={[m.id, ...sub, row.tag].filter(Boolean).join(", ")}
                aria-selected={on && !row.tag}
                aria-disabled={row.tag ? true : undefined}
                aria-posinset={i + 1}
                aria-setsize={count}
                data-active={i === current ? "" : undefined}
                data-first={i === 0 ? "" : undefined}
                style={{ transform: `translateY(${i * rowHeight}px)` }}
                onClick={() => {
                  if (pressSelectedText(selectedAtPress.current, selectedText())) return
                  onActive(i)
                  onToggle(row)
                }}
              >
                <span className="am-box" aria-hidden="true">
                  {on && !row.tag ? <Icon name="check" size="sm" /> : null}
                </span>
                <span className="am-txt">
                  <span className="am-id mono" translate="no" title={m.id}>
                    {m.id}
                  </span>
                  {sub.length ? <span className="am-sub">{sub.join(" · ")}</span> : null}
                </span>
                {row.tag ? <span className="tag tag-mu">{row.tag}</span> : null}
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
