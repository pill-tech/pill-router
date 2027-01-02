import { useEffect, useRef, useState } from "react"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, get } from "../api/client"
import type { ActivityEvent, ActivityEventKind, ActivityEventsPage } from "../api/types"
import { ago, skipReason, when } from "../lib/format"
import { useResource } from "../lib/resource"
import { BlockError, Button, Empty, Skel, notifyError } from "./ui"

export type KindFilter = ActivityEventKind | "all"

/** The log's filters, in plain words. */
export const KIND_FILTERS: ReadonlyArray<{ value: KindFilter; label: string }> = [
  { value: "all", label: "All" },
  { value: "account_switch", label: "Switches" },
  { value: "quota_lock", label: "Quota locks" },
  { value: "reset_redeemed", label: "Resets" },
  { value: "paid_api_spill", label: "Paid API" },
  { value: "signin_alert", label: "Sign-ins" },
  { value: "account_control", label: "Controls" },
  { value: "account_health", label: "Health" },
]

export function eventsPath(o: { limit: number; kind?: KindFilter; accountId?: string | null; beforeId?: number | null }): string {
  const q = new URLSearchParams({ limit: String(o.limit) })
  if (o.kind && o.kind !== "all") q.set("kind", o.kind)
  if (o.accountId) q.set("account_id", o.accountId)
  if (o.beforeId != null) q.set("before_id", String(o.beforeId))
  return `/api/events?${q.toString()}`
}

export type EventTone = "crit" | "warn" | "info"

/** The state an `account_health` event moved to, read from its machine detail. */
function healthStateOf(detail: unknown): string | null {
  if (!detail || typeof detail !== "object") return null
  const st = (detail as { state?: unknown }).state
  return typeof st === "string" ? st : null
}

/** Whether a sign-in alert is the one about logins that end soon, read from its machine detail. */
function isLoginsEnd(detail: unknown): boolean {
  return !!detail && typeof detail === "object" && "login_ends" in detail
}

/**
 * Signal is kept for what needs a person now: errors, sign-in alerts and an account found broken. Everything else
 * stays achromatic: logins that end soon still work, and an account back to healthy is plain information.
 */
export function eventTone(e: Pick<ActivityEvent, "kind" | "severity"> & { detail?: unknown }): EventTone {
  if (e.kind === "account_health") {
    const st = healthStateOf(e.detail)
    if (st === "broken") return "crit"
    if (st === "suspect") return "warn"
    if (st === "healthy" || st === "unverified") return "info"
  }
  if (e.severity === "error" || (e.kind === "signin_alert" && e.severity === "warn" && !isLoginsEnd(e.detail))) return "crit"
  return e.severity === "warn" ? "warn" : "info"
}

/** The router writes summaries in plain words; a bare code that slips through is translated, never shown raw. */
export function plainSummary(s: string): string {
  const t = s.trim()
  if (/^[A-Z][A-Z_]+(:|$)/.test(t)) return skipReason(t)
  return t
}

/** Pages after the first, loaded with "Show more". `key` is the first page's path, so a new filter starts over. */
interface More {
  key: string
  pages: ActivityEventsPage[]
}

/**
 * Newest-first activity, from `GET /api/events`. With `filters`, a row of kind filters sits above the list.
 * `accountId` scopes it to one account. `detail` is never shown: only the router's plain-English summary.
 */
export function ActivityLog({
  now,
  limit,
  accountId,
  filters = false,
  label,
}: {
  now: number
  limit: number
  accountId?: string | null
  filters?: boolean
  label: string
}) {
  const [kind, setKind] = useState<KindFilter>("all")
  const path = eventsPath({ limit, kind, accountId })
  const first = useResource<ActivityEventsPage>(path)
  const [more, setMore] = useState<More>({ key: path, pages: [] })
  const [busy, setBusy] = useState(false)
  // Bumped whenever the first page changes (a new filter or a refresh): a "Show more" reply fetched with the old
  // page's cursor would sit under the new page with the events between them missing, so it is dropped.
  const gen = useRef(0)

  // A refreshed first page (or a new filter) drops the pages loaded under the old one.
  useEffect(() => {
    gen.current++
    setMore({ key: path, pages: [] })
  }, [path, first.data])

  const pages = more.key === path ? more.pages : []
  const last = pages.length ? pages[pages.length - 1] : first.data
  const seen = new Set<number>()
  // A reply for the previous filter can still be on screen while the new one loads: show only what matches.
  const events = [first.data, ...pages]
    .flatMap((p) => p?.events ?? [])
    .filter((e) => (kind === "all" || e.kind === kind) && (!accountId || e.account_id === accountId))
    .filter((e) => (seen.has(e.id) ? false : (seen.add(e.id), true)))

  const showMore = async () => {
    if (!last?.has_more || last.next_before_id == null) return
    const at = path
    const g = gen.current
    setBusy(true)
    try {
      const page = await get<ActivityEventsPage>(eventsPath({ limit, kind, accountId, beforeId: last.next_before_id }))
      if (gen.current === g) setMore((m) => ({ key: at, pages: m.key === at ? [...m.pages, page] : [page] }))
    } catch (e) {
      notifyError(e, "Couldn't load more activity")
    } finally {
      setBusy(false)
    }
  }

  const unsupported = first.error instanceof ApiError && (first.error.status === 404 || first.error.status === 405)

  return (
    <div className="activity">
      {filters ? (
        <div className="chips" role="group" aria-label={`${label}: show`}>
          {KIND_FILTERS.map((f) => (
            <Toggle
              key={f.value}
              pressed={kind === f.value}
              onPressedChange={(p) => {
                if (p) setKind(f.value)
              }}
            >
              {f.label}
            </Toggle>
          ))}
        </div>
      ) : null}
      {unsupported ? (
        <Empty>Activity needs a newer router.</Empty>
      ) : first.error && !first.data ? (
        <BlockError error={first.error} what="activity" onRetry={first.reload} />
      ) : !first.data ? (
        <div role="status" aria-label={`Loading ${label.toLowerCase()}`}>
          <Skel w="100%" h={18} />
        </div>
      ) : events.length === 0 ? (
        <Empty>{kind === "all" ? "Nothing has happened yet." : "Nothing of this kind yet."}</Empty>
      ) : (
        <>
          <ol className="evs" aria-label={label}>
            {events.map((e) => {
              const tone = eventTone(e)
              return (
                <li className={`ev ev-${tone}`} key={e.id}>
                  <span className={tone === "crit" ? "dot dot-sig" : "dot"} aria-hidden="true" />
                  <span className="ev-t">
                    {tone === "crit" ? <span className="sr-only">Needs attention: </span> : null}
                    {plainSummary(e.summary)}
                  </span>
                  <time className="ev-at num" dateTime={e.ts} title={when(e.ts, now)}>
                    {ago(e.ts, now)}
                  </time>
                </li>
              )
            })}
          </ol>
          {last?.has_more && last.next_before_id != null ? (
            <Button className="btn btn-sm ev-more" aria-label={`Show more ${label.toLowerCase()}`} disabled={busy} onClick={() => void showMore()}>
              {busy ? "Loading" : "Show more"}
            </Button>
          ) : null}
        </>
      )}
    </div>
  )
}
