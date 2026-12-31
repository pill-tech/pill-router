import { useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode, type RefObject } from "react"

/** One line of the list. `stop`: arrow keys stop on it, and it holds a button marked `data-col="act"`. */
export interface GridItem {
  key: string
  kind: "row" | "head" | "line"
  stop: boolean
  /** What opens under the row, like its details or why a change was refused. */
  extra?: ReactNode
  render: (at: { tabIndex: 0 | -1 }) => ReactNode
}

const FALLBACK_ROW = 52
const FALLBACK_HEAD = 36
/** Before the list has a size of its own (or in tests), it renders this many pixels of rows. */
const FALLBACK_VIEWPORT = 480
const OVERSCAN = 8

/** Where each line starts, and where the last one ends. */
export function lineTops(heights: readonly number[]): number[] {
  const tops = [0]
  for (const h of heights) tops.push(tops[tops.length - 1]! + h)
  return tops
}

/** The lines a scrolled list renders: what is in view plus `pad` pixels either side. */
export function lineWindow(tops: readonly number[], scrollTop: number, viewport: number, pad: number): [number, number] {
  const count = tops.length - 1
  if (count <= 0) return [0, 0]
  /** The line at `y`. */
  const at = (y: number) => {
    let lo = 0
    let hi = count - 1
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1
      if (tops[mid]! <= y) lo = mid
      else hi = mid - 1
    }
    return lo
  }
  return [at(Math.max(0, scrollTop - pad)), at(Math.max(0, scrollTop) + viewport + pad) + 1]
}

/** Where a key moves among `count` stops, or null for a key that doesn't move. */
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

/** Measures what opened under a row, so the rows below make room. */
function Extra({ onHeight, children }: { onHeight: (px: number) => void; children: ReactNode }) {
  const ref = useRef<HTMLDivElement>(null)
  const report = useRef(onHeight)
  report.current = onHeight
  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    const measure = () => report.current(el.offsetHeight)
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  return (
    <div ref={ref} role="gridcell" aria-colspan={2} className="am-extra">
      {children}
    </div>
  )
}

/**
 * The model list: an ARIA grid that renders only the lines in view, so thousands scroll smoothly. It is one tab stop
 * per column: arrows, Page Up/Down, Home and End move between rows, Left and Right between a row's name and its button,
 * and each is a real button, so Enter and Space press it.
 */
export function ModelGrid({
  id,
  items,
  resetKey,
  scroll,
  focusOn,
  onSearch,
}: {
  id: string
  items: readonly GridItem[]
  /** Changes when the person changes what the list shows, which scrolls it back to the top. */
  resetKey: string
  /** Where the list was scrolled, kept while the form takes its place. */
  scroll: RefObject<number>
  /** A row to show and focus when the list comes back. */
  focusOn: string | null
  /** Typing in the list goes to the search; null just moves there. */
  onSearch: (typed: string | null) => void
}) {
  const ref = useRef<HTMLDivElement>(null)
  const [scrollTop, setScrollTop] = useState(scroll.current)
  const [size, setSize] = useState({ view: 0, row: FALLBACK_ROW, head: FALLBACK_HEAD })
  const [extras, setExtras] = useState<Readonly<Record<string, number>>>({})
  const [activeKey, setActiveKey] = useState<string | null>(focusOn)
  // The column to focus once the active row is on the page.
  const want = useRef<string | null>(focusOn !== null && items.some((x) => x.key === focusOn) ? "act" : null)

  const tops = useMemo(() => lineTops(items.map((x) => (x.kind === "row" ? size.row : size.head) + (x.extra ? (extras[x.key] ?? 0) : 0))), [items, size.row, size.head, extras])
  const stops = useMemo(() => items.flatMap((x, i) => (x.stop ? [i] : [])), [items])
  const found = activeKey === null ? -1 : items.findIndex((x) => x.stop && x.key === activeKey)
  const active = found >= 0 ? found : (stops[0] ?? -1)

  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    const measure = () => {
      const cs = getComputedStyle(el)
      const px = (name: string, fallback: number) => {
        const n = parseFloat(cs.getPropertyValue(name))
        return n > 0 ? n : fallback
      }
      const pad = (parseFloat(cs.paddingTop) || 0) + (parseFloat(cs.paddingBottom) || 0)
      const next = { view: Math.max(0, el.clientHeight - pad), row: px("--am-row", FALLBACK_ROW), head: px("--am-head", FALLBACK_HEAD) }
      setSize((s) => (s.view === next.view && s.row === next.row && s.head === next.head ? s : next))
    }
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  // A new search or provider starts from the top; the first render and a reload of the same view keep their place.
  const shownKey = useRef(resetKey)
  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    if (shownKey.current === resetKey) {
      el.scrollTop = scroll.current
      return
    }
    shownKey.current = resetKey
    el.scrollTop = 0
    scroll.current = 0
    setScrollTop(0)
    setActiveKey(null)
  }, [resetKey, scroll])

  const view = size.view > 0 ? size.view : FALLBACK_VIEWPORT
  const reveal = (i: number) => {
    const el = ref.current
    if (!el) return
    let next = el.scrollTop
    if (tops[i]! < next) next = tops[i]!
    else if (tops[i + 1]! > next + view) next = tops[i + 1]! - view
    if (next !== el.scrollTop) {
      el.scrollTop = next
      scroll.current = next
      setScrollTop(next)
    }
  }
  // Runs after every render: the row to focus may only just have come onto the page.
  useEffect(() => {
    if (want.current === null || active < 0) return
    const row = ref.current?.querySelector(`[data-i="${active}"]`)
    const el = row?.querySelector<HTMLElement>(`[data-col="${want.current}"]`) ?? row?.querySelector<HTMLElement>('[data-col="act"]')
    if (!el) return
    want.current = null
    reveal(active)
    el.focus({ preventScroll: true })
  })

  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.altKey || e.ctrlKey || e.metaKey) return
    const col = (e.target as HTMLElement).dataset.col
    if (!col) return
    const at = stops.indexOf(active)
    if (e.key === "ArrowUp" && at <= 0) {
      e.preventDefault()
      onSearch(null)
      return
    }
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      const other = e.currentTarget.querySelector<HTMLElement>(`[data-i="${active}"] [data-col="${e.key === "ArrowLeft" ? "name" : "act"}"]`)
      if (other) {
        e.preventDefault()
        other.focus()
      }
      return
    }
    const to = moveActive(at, stops.length, e.key, Math.max(1, Math.floor(view / size.row) - 1))
    if (to !== null) {
      e.preventDefault()
      want.current = col
      setActiveKey(items[stops[to]!]!.key)
      reveal(stops[to]!)
    } else if (e.key.length === 1 && e.key.trim()) {
      e.preventDefault()
      onSearch(e.key)
    }
  }

  const [start, end] = lineWindow(tops, scrollTop, view, OVERSCAN * size.row)
  const shown: number[] = []
  for (let i = start; i < end; i++) shown.push(i)
  // The active row stays on the page, so it never loses focus as it scrolls away.
  if (active >= 0 && (active < start || active >= end)) shown.push(active)

  return (
    <div
      id={id}
      ref={ref}
      className="am-list"
      role="grid"
      aria-label="Models"
      aria-rowcount={items.length}
      aria-colcount={2}
      // Rows have scrolled under the controls: the list draws its top rule.
      data-scrolled={scrollTop > 0 ? "" : undefined}
      onKeyDown={onKey}
      onScroll={(e) => {
        scroll.current = e.currentTarget.scrollTop
        setScrollTop(e.currentTarget.scrollTop)
      }}
    >
      <div className="am-space" role="presentation" style={{ height: tops[tops.length - 1] }}>
        {shown.map((i) => {
          const item = items[i]!
          return (
            <div
              key={item.key}
              role="row"
              aria-rowindex={i + 1}
              className={`am-item am-item-${item.kind}`}
              data-i={i}
              data-open={item.extra ? "" : undefined}
              style={{ transform: `translateY(${tops[i]}px)`, height: tops[i + 1]! - tops[i]! }}
              onFocus={() => item.stop && setActiveKey(item.key)}
            >
              {item.render({ tabIndex: i === active ? 0 : -1 })}
              {item.extra ? (
                <Extra onHeight={(px) => setExtras((s) => (s[item.key] === px ? s : { ...s, [item.key]: px }))}>{item.extra}</Extra>
              ) : null}
            </div>
          )
        })}
      </div>
    </div>
  )
}

/** Moves the keyboard from the search into the list: its first row's button. */
export function enterGrid(id: string): boolean {
  const el = document.getElementById(id)?.querySelector<HTMLElement>('[data-col="act"][tabindex="0"]')
  el?.focus()
  return !!el
}
