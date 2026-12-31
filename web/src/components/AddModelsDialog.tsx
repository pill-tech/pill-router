import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode, type RefObject } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle } from "@ui-sdk/react/dialog"
import { Input } from "@ui-sdk/react/input"
import { Menu, MenuContent, MenuItem, MenuItemIndicator, MenuRadioGroup, MenuRadioItem, MenuSeparator, MenuTrigger } from "@ui-sdk/react/menu"
import { errorMessage, post } from "../api/client"
import type { ApiProvider, ApiProviderDiscovery, CatalogRefreshSummary, DirectoryModel, ModelDetails, ModelSourceChange, SourceModel, SourceState } from "../api/types"
import { ago } from "../lib/format"
import {
  SUGGESTED_MODELS,
  acceptsWords,
  directoryDetails,
  filterModels,
  formatContext,
  lastSource,
  listReason,
  modelName,
  plainReason,
  refusal,
  rememberSource,
  type Source,
} from "../lib/modelSources"
import { invalidate, useNow } from "../lib/resource"
import { Link, navigate } from "../lib/router"
import { sourcePath, useDirectory, useSourceModels } from "../lib/useModelSource"
import { CustomModelForm, type FormSeed } from "./CustomModelForm"
import { Icon } from "./Icon"
import { ModelGrid, enterGrid, type GridItem } from "./ModelGrid"
import { Button, SwitchRow, notifyError } from "./ui"

/** A change that takes longer than this says so. */
const SLOW_MS = 1000
const SKELETON_ROWS = 7
/** The shortest and longest text models.dev is searched for. */
const DIRECTORY_CHARS = [2, 200] as const

/** Providers that couldn't be loaded, so the menu lacks them. */
export interface Unloaded {
  /** Which ones: `accounts`, `custom APIs` or both. */
  what: string
  reason: string
  retry: () => void
  /** They are being loaded again. */
  busy: boolean
}

const num = (n: number) => n.toLocaleString("en-US")
const modelsWord = (n: number) => `${num(n)} ${n === 1 ? "model" : "models"}`

/** On touch the search doesn't take focus on open: the keyboard would cover the list. */
const isTouch = () => typeof window !== "undefined" && !!window.matchMedia?.("(pointer: coarse)").matches

/**
 * Adds and removes the models one provider lists, each at once by its own button. The router says what may be done
 * with each; this only shows it.
 */
export function AddModelsDialog({
  open,
  onOpenChange,
  sources,
  initial,
  onEditRoute,
  unloaded = null,
  suggested = SUGGESTED_MODELS,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  /** The provider menu, in its order. */
  sources: readonly Source[]
  /** The provider to open on, by key; otherwise the last one used here. */
  initial?: string | null
  /** Opens a route that has a model's name. */
  onEditRoute: (route: string) => void
  unloaded?: Unloaded | null
  /** Ids of a custom API's models shown first. Without one the API lists, the group stays hidden. */
  suggested?: readonly string[]
}) {
  const [busy, setBusy] = useState(false)
  const searchRef = useRef<HTMLInputElement>(null)
  const titleRef = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    if (!open) setBusy(false)
  }, [open])
  // The first providers came in after a retry: the window starts over on them, and its button took the focus with it.
  const none = sources.length === 0
  const wasNone = useRef(none)
  useEffect(() => {
    if (open && wasNone.current && !none) (isTouch() ? titleRef : searchRef).current?.focus()
    wasNone.current = none
  }, [open, none])
  return (
    <Dialog open={open} onOpenChange={onOpenChange} dismissible={!busy}>
      <DialogBackdrop />
      <DialogContent className="am" initialFocus={() => (isTouch() ? titleRef.current : (searchRef.current ?? titleRef.current))}>
        <Body
          key={none ? "none" : "some"}
          sources={sources}
          unloaded={unloaded}
          initial={initial ?? null}
          suggested={suggested}
          onBusy={setBusy}
          onClose={() => onOpenChange(false)}
          onEditRoute={onEditRoute}
          searchRef={searchRef}
          titleRef={titleRef}
        />
      </DialogContent>
    </Dialog>
  )
}

interface Pending {
  to: SourceState
  slow: boolean
}

/** A row: a listed model, or one models.dev knows. */
interface Row {
  model: SourceModel
  directory?: DirectoryModel
  /** Its id is only models.dev's, not known to be this API's: adding it goes through the form. */
  inexact?: boolean
}

/** Mounted on open, so every open starts fresh and closing cancels its loads. */
function Body({
  sources,
  unloaded,
  initial,
  suggested,
  onBusy,
  onClose,
  onEditRoute,
  searchRef,
  titleRef,
}: {
  sources: readonly Source[]
  unloaded: Unloaded | null
  initial: string | null
  suggested: readonly string[]
  onBusy: (busy: boolean) => void
  onClose: () => void
  onEditRoute: (route: string) => void
  searchRef: RefObject<HTMLInputElement | null>
  titleRef: RefObject<HTMLHeadingElement | null>
}) {
  const uid = useId()
  const listId = `${uid}-list`
  const now = useNow()
  const [touch] = useState(isTouch)
  const [opening] = useState(() => [initial, lastSource()].find((k) => k !== null && sources.some((s) => s.key === k)) ?? null)
  const [key, setKey] = useState<string | null>(opening ?? sources[0]?.key ?? null)
  // Nothing says where to start: the first provider with something to add, looked for in the menu's order.
  const [scanning, setScanning] = useState(opening === null && sources.length > 1)
  const source = sources.find((s) => s.key === key) ?? sources[0] ?? null
  const isApi = source?.kind === "api_provider"
  const from = useSourceModels(source)
  const models = useMemo(() => from.list?.models ?? [], [from.list])
  const status = from.list?.list.status
  const gone = from.phase === "unsupported"

  const [query, setQueryText] = useState("")
  const [details, setDetails] = useState<string | null>(null)
  const [form, setForm] = useState<FormSeed | null>(null)
  const [focusOn, setFocusOn] = useState<string | null>(null)
  const [pending, setPending] = useState<Readonly<Record<string, Pending>>>({})
  const [refused, setRefused] = useState<Readonly<Record<string, string>>>({})
  const [said, setSaid] = useState("")
  const [discovery, setDiscovery] = useState<Readonly<Record<string, ApiProviderDiscovery | undefined>>>({})
  const [discoveryError, setDiscoveryError] = useState<string | null>(null)
  const scroll = useRef(0)
  const sourceRef = useRef<HTMLButtonElement>(null)
  // What each model had when it was removed here, to send back if it is added again.
  const removed = useRef(new Map<string, ModelDetails>())
  const inFlight = useRef(new Set<string>())

  // The page behind reloads once, when the window closes; a change that ends after that reloads it itself.
  const alive = useRef(true)
  const changed = useRef(false)
  const touchPage = useCallback(() => {
    if (alive.current) changed.current = true
    else invalidate()
  }, [])
  useEffect(() => {
    alive.current = true
    return () => {
      alive.current = false
      if (changed.current) invalidate()
      changed.current = false
    }
  }, [])
  const shownKey = useRef(key)
  shownKey.current = source?.key ?? null
  /** The window is open on this provider, so what happened to it can be said there. */
  const showing = (at: string) => alive.current && shownKey.current === at

  useEffect(() => {
    if (!scanning || from.phase === "loading") return
    const at = sources.findIndex((s) => s.key === source?.key)
    if (models.some((m) => m.state === "available")) setScanning(false)
    else if (at + 1 < sources.length) setKey(sources[at + 1]!.key)
    else {
      setScanning(false)
      setKey(sources[0]?.key ?? null)
    }
  }, [scanning, from.phase, models, sources, source])
  const loading = scanning || (from.phase === "loading" && !from.list)

  const setQuery = (text: string) => {
    setQueryText(text)
    setDetails(null)
    setFocusOn(null)
    from.mergeLate()
    scroll.current = 0
  }
  const pickSource = (next: string) => {
    setScanning(false)
    rememberSource(next)
    if (next === source?.key) return
    setKey(next)
    setFocusOn(null)
    setQueryText("")
    setDetails(null)
    setRefused({})
    setDiscoveryError(null)
    scroll.current = 0
  }

  const text = query.trim()
  const own = useMemo(() => filterModels(models, text), [models, text])
  const ownIds = useMemo(() => new Set(models.map((m) => m.id)), [models])
  // models.dev only helps where the API's own list doesn't: no match in it, or no list.
  const short = own.length === 0 || status !== "ok"
  const askDirectory = isApi && !!from.list && !loading && short && text.length >= DIRECTORY_CHARS[0] && text.length <= DIRECTORY_CHARS[1]
  const directory = useDirectory(source?.id ?? null, askDirectory ? { q: text } : null)

  // ------------------------------------------------------------ changes

  /**
   * Something changed at a provider that isn't on screen by now. Only the router can say how the rows that are stand:
   * their list and what models.dev found there are read again.
   */
  const reread = () => {
    if (!alive.current) return
    void from.read("late")
    directory.again()
  }
  /** What the router answered for a model at one provider. On screen, that changes its row alone. */
  const settle = (at: string, model: SourceModel) => {
    from.settle(at, model)
    if (showing(at)) directory.settle(model.id, model)
    else reread()
  }
  const settleState = (at: string, m: SourceModel, next: { state: SourceState; route?: string }) => {
    const { route: _, ...rest } = m
    settle(at, { ...rest, state: next.state, ...(next.route ? { route: next.route } : {}) })
  }

  const change = async ({ model: m, directory: found }: Row) => {
    if (!source) return
    const at = source.key
    const slot = `${at}\n${m.id}`
    if (inFlight.current.has(slot)) return
    const adding = m.state !== "added"
    inFlight.current.add(slot)
    rememberSource(at)
    setRefused(({ [m.id]: _, ...rest }) => rest)
    // Emptied, so the same words are read out again.
    setSaid("")
    setPending((p) => ({ ...p, [slot]: { to: adding ? "added" : "available", slow: false } }))
    const timer = setTimeout(() => setPending((p) => (p[slot] ? { ...p, [slot]: { ...p[slot], slow: true } } : p)), SLOW_MS)
    try {
      const say = source.kind === "api_provider" && adding ? (removed.current.get(slot) ?? (found ? directoryDetails(found) : undefined)) : undefined
      const r = await post<ModelSourceChange>(`${sourcePath(source)}/${adding ? "add" : "remove"}`, { model: m.id, ...(say ? { details: say } : {}) })
      if (adding) removed.current.delete(slot)
      else if (r.details) removed.current.set(slot, r.details)
      else removed.current.delete(slot)
      settle(at, r.model)
      // By the name it had here. A subscription only takes back what it lists, and its list says that itself.
      if (!adding && source.kind === "api_provider") from.keep(at, m.display_name && !r.model.display_name ? { ...r.model, display_name: m.display_name } : r.model)
      setSaid(`${modelName(m)} ${adding ? "added" : "removed"}`)
      touchPage()
    } catch (e) {
      const { reason, now: state } = refusal(e)
      if (state) {
        settleState(at, m, state)
        // Changed elsewhere since the page behind loaded.
        touchPage()
      }
      if (showing(at)) {
        setRefused((r) => ({ ...r, [m.id]: reason }))
        setSaid(`${modelName(m)}: ${reason}`)
      } else notifyError(e, `Couldn't ${adding ? "add" : "remove"} ${modelName(m)}`)
    } finally {
      clearTimeout(timer)
      inFlight.current.delete(slot)
      setPending(({ [slot]: _, ...rest }) => rest)
    }
  }

  const api: ApiProvider | undefined = source?.api
  const auto = api ? (discovery[api.id] ?? api.discovery) : undefined
  const switchAuto = async (on: boolean) => {
    if (!api || !source) return
    const slot = `auto\n${api.id}`
    if (inFlight.current.has(slot)) return
    const at = source.key
    const before = auto
    inFlight.current.add(slot)
    setDiscoveryError(null)
    setDiscovery((d) => ({ ...d, [api.id]: { ...before, enabled: on } }))
    let problem: string | null = null
    let failed = `Couldn't turn ${on ? "on" : "off"} automatic adding for ${source.name}`
    try {
      const saved = await post<ApiProvider>(`/api/providers/${encodeURIComponent(api.id)}/discovery`, { enabled: on })
      setDiscovery((d) => ({ ...d, [api.id]: saved.discovery ?? { ...before, enabled: on } }))
      touchPage()
      // Saved: it can be switched again while the list below is still being asked for.
      inFlight.current.delete(slot)
      // Turned on, it adds what is listed now rather than at the next round.
      if (on) {
        failed = `Couldn't refresh ${source.name}`
        try {
          const sum = await post<CatalogRefreshSummary>("/api/models/refresh", { source_kind: "api_provider", source_id: api.id })
          problem = !sum.enabled ? "Model discovery is off" : sum.errors[0] ? listReason(sum.errors[0].message) : null
        } catch (e) {
          problem = plainReason(errorMessage(e))
        }
        // Only now does the page behind have what it added.
        touchPage()
      }
      if (showing(at)) void from.read("again")
      else reread()
    } catch (e) {
      setDiscovery((d) => ({ ...d, [api.id]: before }))
      problem = plainReason(errorMessage(e))
    }
    inFlight.current.delete(slot)
    if (showing(at)) setDiscoveryError(problem)
    else if (problem) notifyError(new Error(problem), failed)
  }

  // Each provider's newest refresh: only that one says how it went.
  const refreshes = useRef(new Map<string, number>())
  const refresh = async () => {
    if (!source) return
    const { key: at, name } = source
    const turn = (refreshes.current.get(at) ?? 0) + 1
    refreshes.current.set(at, turn)
    // A subscription's models are routed as soon as they are found, so the page behind changes too, again once all are in.
    if (!isApi) touchPage()
    let end = await from.read("refresh")
    if (isApi) return
    touchPage()
    while (end.cut && refreshes.current.get(at) === turn) {
      if (!showing(at)) {
        if (end.problem) notifyError(new Error(end.problem.reason), `Couldn't refresh ${name}`)
        reread()
        return
      }
      // Left and back again meanwhile: the list on screen was read before this refresh was done.
      end = await from.read("again", end.problem)
    }
  }
  const back = (focus: string | null) => {
    setForm(null)
    setFocusOn(focus)
  }
  // Back from the form, the search takes the focus unless a row does.
  const wasForm = useRef(false)
  useEffect(() => {
    if (wasForm.current && !form && !focusOn) (touch ? titleRef : searchRef).current?.focus()
    wasForm.current = form !== null
  }, [form, focusOn, touch, titleRef, searchRef])

  // ------------------------------------------------------------ rows

  const row = (prefix: string, r: Row): GridItem => {
    const m = r.model
    const wait = source ? pending[`${source.key}\n${m.id}`] : undefined
    const state = wait?.to ?? m.state
    const rowKey = `${prefix}${m.id}`
    const opened = details === rowKey
    const reason = refused[m.id]
    const named = modelName(m) !== m.id
    // A list cut short, or one that couldn't be read, can't say what isn't on it.
    const unlisted = !r.directory && !m.listed && status === "ok" && !from.list?.truncated
    const meta = wait?.slow ? "Saving" : unlisted ? "Not listed" : null
    const act = (() => {
      if (state === "elsewhere") return { text: "Edit route", cls: "btn btn-sm btn-ghost", run: () => m.route && onEditRoute(m.route) }
      if (state === "added") return { text: "Remove", cls: "btn btn-sm btn-ghost", run: () => void change(r) }
      return { text: "Add", cls: "btn btn-sm", run: r.inexact ? () => setForm({ id: m.id, directory: r.directory }) : () => void change(r) }
    })()
    return {
      key: rowKey,
      kind: "row",
      stop: true,
      render: ({ tabIndex }) => (
        <div className="am-row" role="presentation">
          <div role="gridcell" className="am-cell">
            <Button className="am-open" data-col="name" tabIndex={tabIndex} aria-expanded={opened} onClick={() => setDetails(opened ? null : rowKey)}>
              <span className={named ? "am-name" : "am-name mono"} translate="no">
                {modelName(m)}
              </span>
              {named ? (
                <span className="am-id mono" translate="no">
                  {m.id}
                </span>
              ) : null}
            </Button>
            {meta ? <span className="am-meta">{meta}</span> : null}
          </div>
          <div role="gridcell" className="am-act">
            <Button className={act.cls} data-col="act" tabIndex={tabIndex} aria-label={`${act.text} ${state === "elsewhere" && m.route ? m.route : modelName(m)}`} aria-busy={wait ? true : undefined} onClick={act.run}>
              {act.text}
            </Button>
          </div>
        </div>
      ),
      extra:
        reason || opened ? (
          <>
            {reason ? <p className="am-reason">{reason}</p> : null}
            {opened ? <Details model={m} onEdit={isApi && state === "added" && !wait ? () => setForm({ id: m.id, edit: m, row: rowKey }) : undefined} /> : null}
          </>
        ) : undefined,
    }
  }
  const line = (lineKey: string, words: string): GridItem => ({
    key: lineKey,
    kind: "line",
    stop: false,
    render: () => (
      <div role="gridcell" aria-colspan={2} className="am-line">
        {words}
      </div>
    ),
  })
  const head = (headKey: string, words: string, end?: ReactNode): GridItem => ({
    key: headKey,
    kind: "head",
    stop: false,
    render: () => (
      <div role="gridcell" aria-colspan={2} className="am-group">
        <span>{words}</span>
        {end}
      </div>
    ),
  })

  const items: GridItem[] = []
  if (source && from.list && !loading) {
    const first = isApi && text === "" ? suggested.flatMap((id) => models.filter((m) => m.id === id && m.listed)) : []
    if (first.length > 0) {
      const open = first.filter((m) => m.state === "available")
      items.push(
        head(
          "h:suggested",
          "Suggested",
          open.length > 0 ? (
            <Button className="btn btn-sm btn-ghost" onClick={() => open.forEach((m) => void change({ model: m }))}>
              Add all
            </Button>
          ) : null
        ),
        ...first.map((m) => row("s:", { model: m })),
        head("h:all", "All models")
      )
    }
    for (const m of own) items.push(row("m:", { model: m }))
    const found = directory.answer?.status === "ok" ? directory.answer.models.filter((m) => !ownIds.has(m.id)) : []
    if (found.length > 0) {
      const inexact = !directory.answer!.exact
      items.push(head("h:directory", status === "ok" && !from.list.truncated ? `Not listed by ${source.name}` : "models.dev"))
      for (const m of found) items.push(row("d:", { model: { ...m, listed: false }, directory: m, inexact }))
    }
    if (directory.asking) items.push(line("l:asking", "Searching models.dev"))
    else if (askDirectory && directory.answer?.status === "unreachable") items.push(line("l:unreachable", "models.dev unreachable"))
    else if (own.length + found.length === 0 && text !== "") items.push(line("l:none", "No matches"))
    else if (models.length === 0 && status === "ok") items.push(line("l:empty", "No models"))
    const exact = [...models, ...from.late, ...found].some((m) => m.id === text)
    if (isApi && short && text !== "" && !/\s/.test(text) && !directory.asking && !exact) {
      items.push({
        key: "custom",
        kind: "row",
        stop: true,
        render: ({ tabIndex }) => (
          <div role="gridcell" aria-colspan={2} className="am-cell am-custom">
            <Button className="btn btn-sm btn-line" data-col="act" tabIndex={tabIndex} aria-label={`Add “${text}” as a custom model`} onClick={() => setForm({ id: text })}>
              <Icon name="plus" size="sm" />
              <span className="am-custom-words">
                <span>Add “</span>
                <span className="am-custom-id" translate="no">
                  {text}
                </span>
                <span>” as a custom model</span>
              </span>
            </Button>
          </div>
        ),
      })
    }
  }

  // ------------------------------------------------------------ view

  if (form && source) {
    return (
      <CustomModelForm
        source={source}
        seed={form}
        models={models}
        removed={(id) => removed.current.get(`${source.key}\n${id}`)}
        touch={touch}
        onBusy={onBusy}
        onState={(id, next) => {
          const m = models.find((x) => x.id === id)
          if (m) settleState(source.key, m, next)
          else from.settleKept(source.key, id, next)
          directory.settle(id, next)
          touchPage()
        }}
        onBack={() => back(form.row ?? null)}
        onAdded={(m) => {
          rememberSource(source.key)
          removed.current.delete(`${source.key}\n${m.id}`)
          from.settle(source.key, m)
          from.mergeLate()
          if (filterModels([m], text).length === 0) setQueryText("")
          setSaid(`${modelName(m)} added`)
          setRefused(({ [m.id]: _, ...rest }) => rest)
          touchPage()
          back(`m:${m.id}`)
        }}
        onEdited={(id) => {
          setSaid("Saved")
          touchPage()
          void from.read("again")
          back(`m:${id}`)
        }}
      />
    )
  }

  const listing = loading || from.phase === "loading"
  const read = listing || gone ? undefined : status
  // One count, always of the list's own rows: those that match, or all of them.
  const tally = () => {
    if (loading || models.length === 0) return ""
    if (text) return `${num(own.length)} of ${num(models.length)}`
    if (status !== "ok") return ""
    if (!from.list?.truncated) return modelsWord(models.length)
    const unlisted = models.filter((m) => !m.listed).length
    return `${num(models.length)} of ${modelsWord((from.list.total ?? models.length - unlisted) + unlisted)}`
  }
  const reason = listReason(from.list?.list.message)
  const problem = read === "failed" ? ["Couldn't list models", reason] : read === "ok" && from.problem ? ["Couldn't refresh", from.problem.reason] : []
  const retry = read === "failed" || (read === "ok" && !!from.problem?.retry)
  const elsewhere = isApi && !loading && (status === "failed" || status === "none") ? "Search models.dev" : "Search models"

  return (
    <>
      <div className="am-top am-controls">
        <div className="am-head">
          <DialogTitle ref={titleRef} tabIndex={-1}>
            Add models
          </DialogTitle>
          <DialogClose className="btn btn-ghost btn-icon am-icon am-close" aria-label="Close">
            <Icon name="close" />
          </DialogClose>
        </div>
        {source ? (
          <>
            <div className="am-bar">
              <Menu>
                <MenuTrigger ref={sourceRef} className="am-source" aria-label={`Provider: ${source.name}, ${source.tag}`}>
                  <span className="am-source-name">{source.name}</span>
                  <span className="am-kind">{source.tag}</span>
                  <Icon name="down" size="sm" />
                </MenuTrigger>
                <MenuContent className="am-menu" side="bottom" align="start" sideOffset={6} collisionPadding={8} finalFocus={() => sourceRef.current}>
                  <MenuRadioGroup value={source.key} onValueChange={(v) => pickSource(v)}>
                    {sources.map((s) => (
                      <MenuRadioItem key={s.key} className="am-mi" value={s.key} label={s.name} closeOnSelect>
                        <span className="am-mi-name">{s.name}</span>
                        <span className="am-kind">{s.tag}</span>
                        <MenuItemIndicator className="am-mi-check" keepMounted>
                          <Icon name="check" size="sm" />
                        </MenuItemIndicator>
                      </MenuRadioItem>
                    ))}
                  </MenuRadioGroup>
                  <MenuSeparator className="am-sep" />
                  <MenuItem
                    className="am-mi"
                    onSelect={() => {
                      onClose()
                      navigate("/accounts")
                    }}
                  >
                    Add provider
                  </MenuItem>
                </MenuContent>
              </Menu>
              {gone ? null : (
                <>
                  <div className="am-field">
                    <Icon name="search" size="sm" />
                    <Input
                      ref={searchRef}
                      className="am-q"
                      type="search"
                      value={query}
                      onValueChange={(v) => {
                        setScanning(false)
                        setQuery(v)
                      }}
                      onKeyDown={(e: KeyboardEvent<HTMLInputElement>) => {
                        if (e.key === "ArrowDown" && enterGrid(listId)) e.preventDefault()
                      }}
                      placeholder={elsewhere}
                      aria-label={elsewhere}
                      aria-controls={listId}
                      autoComplete="off"
                      autoCapitalize="none"
                      spellCheck={false}
                    />
                    <span className="am-count" aria-live="polite">
                      {tally()}
                    </span>
                  </div>
                  <p className="am-when">
                    <span aria-live="polite">{listing ? "Listing models" : read === "none" ? "No model list" : ""}</span>
                    {read === "ok" && from.list?.fetched_at ? (
                      <>
                        <span className="am-when-word">Listed </span>
                        {ago(from.list.fetched_at, now)}
                      </>
                    ) : null}
                  </p>
                  <Button className="btn btn-ghost btn-icon am-icon am-refresh" aria-label="Refresh models" title="Refresh models" onClick={() => void refresh()}>
                    <Icon name="refresh" />
                  </Button>
                </>
              )}
            </div>
            {api && !gone && !loading ? (
              <div className="am-auto">
                <SwitchRow label="Add all models automatically" checked={auto?.enabled ?? false} onChange={switchAuto} />
                {auto?.include?.length || auto?.exclude?.length ? (
                  <dl className="am-patterns">
                    {auto.include?.length ? (
                      <div>
                        <dt>Include</dt>
                        <dd className="mono" translate="no">
                          {auto.include.join(", ")}
                        </dd>
                      </div>
                    ) : null}
                    {auto.exclude?.length ? (
                      <div>
                        <dt>Exclude</dt>
                        <dd className="mono" translate="no">
                          {auto.exclude.join(", ")}
                        </dd>
                      </div>
                    ) : null}
                  </dl>
                ) : null}
                {discoveryError ? (
                  <p className="am-reason" role="alert">
                    {discoveryError}
                  </p>
                ) : null}
              </div>
            ) : null}
            <div className="am-problem" aria-live="polite">
              {problem.length > 0 ? (
                <p>
                  {problem[0]}
                  {problem[1] ? <span> · {problem[1]}</span> : null}
                  {retry ? (
                    <>
                      {" "}
                      <Button
                        className="am-retry"
                        onClick={() => {
                          void refresh()
                          // The button goes while the list reloads; the search keeps the focus in the window.
                          searchRef.current?.focus()
                        }}
                      >
                        Try again
                      </Button>
                    </>
                  ) : null}
                </p>
              ) : null}
              {unloaded ? (
                <NotLoaded
                  {...unloaded}
                  retry={() => {
                    unloaded.retry()
                    searchRef.current?.focus()
                  }}
                />
              ) : null}
            </div>
          </>
        ) : null}
      </div>
      <p className="sr-only" aria-live="polite">
        {said}
      </p>
      {!source && unloaded ? (
        <div className="am-list am-blank">
          <NotLoaded {...unloaded} />
        </div>
      ) : !source ? (
        <div className="am-list am-blank">
          <p>No providers yet</p>
          <Link className="btn" to="/accounts">
            Add provider
          </Link>
        </div>
      ) : gone ? (
        <div className="am-list am-blank">
          <p>Models can't be changed here</p>
        </div>
      ) : loading ? (
        <div id={listId} className="am-list am-list-loading" aria-busy="true">
          {Array.from({ length: SKELETON_ROWS }, (_, i) => (
            <div key={i} className="am-skel" aria-hidden="true">
              <span>
                <i />
                <i />
              </span>
              <i className="am-skel-act" />
            </div>
          ))}
        </div>
      ) : items.length === 0 ? (
        <div id={listId} className="am-list" />
      ) : (
        <ModelGrid
          id={listId}
          items={items}
          resetKey={`${source.key}\n${text}`}
          scroll={scroll}
          focusOn={focusOn}
          onSearch={(typed) => {
            if (typed !== null) setQuery(query + typed)
            searchRef.current?.focus()
          }}
        />
      )}
      <div className="am-foot">
        <DialogClose className="btn btn-inv">Done</DialogClose>
        {isApi && !gone && !loading ? (
          <Button className="btn btn-line" onClick={() => setForm({ id: /\s/.test(text) ? "" : text })}>
            Custom model
          </Button>
        ) : null}
      </div>
    </>
  )
}

/** Which providers couldn't be loaded, and why. */
function NotLoaded({ what, reason, retry, busy }: Unloaded) {
  return (
    <p>
      Couldn't load {what}
      {reason ? <span> · {reason}</span> : null}{" "}
      <Button className="am-retry" disabled={busy} focusableWhenDisabled onClick={retry}>
        Try again
      </Button>
    </p>
  )
}

/** What is known of one model, in labelled values. The row above has its name and id: they are here only when cut short there. */
function Details({ model: m, onEdit }: { model: SourceModel; onEdit?: () => void }) {
  const ref = useRef<HTMLDivElement>(null)
  const [cut, setCut] = useState({ name: false, id: false })
  useLayoutEffect(() => {
    const row = ref.current?.closest(".am-item")?.querySelector<HTMLElement>(".am-open")
    if (!row) return
    const measure = () => {
      const isCut = (part: string) => {
        const el = row.querySelector(part)
        return !!el && el.scrollWidth > el.clientWidth
      }
      setCut({ name: isCut(".am-name:not(.mono)"), id: isCut(".mono") })
    }
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(row)
    return () => ro.disconnect()
  }, [])
  const facts: Array<[string, ReactNode]> = []
  if (cut.name) facts.push(["Name", modelName(m)])
  if (cut.id)
    facts.push([
      "ID",
      <span key="id" className="mono" translate="no">
        {m.id}
      </span>,
    ])
  if (m.context_window) facts.push(["Context", formatContext(m.context_window)])
  if (m.input_modalities?.length) facts.push(["Accepts", acceptsWords(m.input_modalities)])
  if (m.image_generation) facts.push(["Creates", "Images"])
  if (m.efforts?.length) facts.push(["Efforts", m.efforts.join(", ")])
  if (m.default_effort) facts.push(["Default effort", m.default_effort])
  if (m.state === "elsewhere" && m.route)
    facts.push([
      "Route",
      <span key="route" className="mono" translate="no">
        {m.route}
      </span>,
    ])
  return (
    <div ref={ref} className="am-details">
      {facts.length > 0 ? (
        <dl>
          {facts.map(([k, v]) => (
            <div key={k}>
              <dt>{k}</dt>
              <dd>{v}</dd>
            </div>
          ))}
        </dl>
      ) : onEdit ? null : (
        <p>No details</p>
      )}
      {onEdit ? (
        <Button className="btn btn-sm" aria-label={`Edit ${modelName(m)}`} onClick={onEdit}>
          Edit
        </Button>
      ) : null}
    </div>
  )
}
