import { useLayoutEffect, useRef, useState, type PointerEvent } from "react"
import type { ForecastPoint } from "../api/types"
import { clock, weekday } from "../lib/format"

export interface ChartMark {
  t: string
  label: string
}

const M = { l: 44, r: 12, t: 34, b: 28 }

function useWidth<T extends HTMLElement>(fallback: number) {
  const ref = useRef<T>(null)
  const [w, setW] = useState(fallback)
  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    const measure = () => {
      const next = Math.round(el.getBoundingClientRect().width)
      if (next > 0) setW(next)
    }
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  return [ref, w] as const
}

export function RunwayChart({
  points,
  scenario,
  horizonHours,
  marks,
  title,
  now,
}: {
  points: ForecastPoint[]
  scenario: "with" | "without"
  horizonHours: number
  marks: ChartMark[]
  title: string
  now: number
}) {
  const [ref, measured] = useWidth<HTMLElement>(900)
  const [scrubT, setScrubT] = useState<number | null>(null)
  // A finger only scrubs once it clearly moves sideways, so scrolling the page past the chart never flashes it.
  const touch = useRef<{ id: number; x: number; y: number; on: boolean } | null>(null)
  const W = Math.max(300, measured)
  const narrow = W < 560
  const H = narrow ? 210 : 260
  const IW = W - M.l - M.r
  const IH = H - M.t - M.b
  const t0 = now
  const t1 = now + horizonHours * 3_600_000
  const x = (t: number) => M.l + ((t - t0) / (t1 - t0)) * IW
  const y = (v: number) => M.t + (1 - Math.max(0, Math.min(100, v)) / 100) * IH
  const pts = points.map((p) => ({ t: Date.parse(p.t), w: p.with_resets, wo: p.without_resets })).filter((p) => p.t >= t0 - 3_600_000 && p.t <= t1)
  const active = pts.map((p) => [p.t, scenario === "with" ? p.w : p.wo] as const)
  const ghost = pts.map((p) => [p.t, scenario === "with" ? p.wo : p.w] as const)
  const path = (arr: ReadonlyArray<readonly [number, number]>) =>
    arr.map(([t, v], i) => `${i ? "L" : "M"}${x(t).toFixed(1)},${y(v).toFixed(1)}`).join("")

  let gain = ""
  if (scenario === "with") {
    const spans: Array<typeof pts> = []
    let cur: typeof pts = []
    for (const p of pts) {
      if (p.w - p.wo > 0.5) cur.push(p)
      else if (cur.length) {
        spans.push(cur)
        cur = []
      }
    }
    if (cur.length) spans.push(cur)
    gain = spans
      .map(
        (s) =>
          `M${x(s[0]!.t).toFixed(1)},${y(s[0]!.wo).toFixed(1)}` +
          s.map((p) => `L${x(p.t).toFixed(1)},${y(p.w).toFixed(1)}`).join("") +
          [...s].reverse().map((p) => `L${x(p.t).toFixed(1)},${y(p.wo).toFixed(1)}`).join("") +
          "Z"
      )
      .join("")
  }

  const dry = active.find(([, v]) => v <= 0.01)
  const days: number[] = []
  const d = new Date(t0)
  d.setHours(24, 0, 0, 0)
  const every = (horizonHours > 24 * 8 ? 2 : 1) * (narrow ? 2 : 1)
  for (let t = d.getTime(), i = 0; t < t1; t += 86_400_000, i++) if (i % every === 0) days.push(t)

  const visibleMarks = marks
    .map((m) => ({ ...m, ts: Date.parse(m.t) }))
    .filter((m) => m.ts > t0 && m.ts < t1)
    .sort((a, b) => a.ts - b.ts)
  let lastX = -Infinity
  let row = 0
  const placed = visibleMarks.map((m) => {
    const mx = x(m.ts)
    row = mx - lastX < (narrow ? 120 : 170) ? (row + 1) % 2 : 0
    lastX = mx
    return { ...m, mx, ly: row ? 26 : 12 }
  })
  const dryX = dry ? x(dry[0]) : null
  const dryLabel = dry ? (narrow ? `Dry ${weekday(new Date(dry[0]))}` : `Dry ${weekday(new Date(dry[0]))} ${clock(new Date(dry[0]))}`) : ""
  const dryLabelRow = placed.some((p) => dryX !== null && Math.abs(p.mx - dryX) < 170 && p.ly === 12) ? 26 : 12

  const edge = narrow ? 110 : 160
  const anchor = (px: number) => (px > W - edge ? "end" : "start")
  const off = (px: number) => (px > W - edge ? -6 : 6)

  const scrubAt = (e: PointerEvent<SVGSVGElement>) => {
    const box = e.currentTarget.getBoundingClientRect()
    if (!box.width || active.length === 0) return
    const px = ((e.clientX - box.left) / box.width) * W
    const t = t0 + ((Math.max(M.l, Math.min(W - M.r, px)) - M.l) / IW) * (t1 - t0)
    let best = active[0]!
    for (const p of active) if (Math.abs(p[0] - t) < Math.abs(best[0] - t)) best = p
    setScrubT(best[0])
  }
  const scrub = scrubT === null ? undefined : active.find(([t]) => t === scrubT)
  const scrubX = scrub ? x(scrub[0]) : 0
  const scrubLabel = scrub ? `${weekday(new Date(scrub[0]))} ${clock(new Date(scrub[0]))} · ${Math.round(scrub[1])}%` : ""

  return (
    <figure className="chart" style={{ margin: 0 }} ref={ref}>
      <svg
        viewBox={`0 0 ${W} ${H}`}
        width={W}
        height={H}
        role="img"
        aria-label={title}
        onPointerDown={(e) => {
          if (e.pointerType === "mouse") return scrubAt(e)
          touch.current = { id: e.pointerId, x: e.clientX, y: e.clientY, on: false }
        }}
        onPointerMove={(e) => {
          if (e.pointerType === "mouse") return scrubAt(e)
          const t = touch.current
          if (!t || t.id !== e.pointerId) return
          if (!t.on) {
            const dx = e.clientX - t.x
            const dy = e.clientY - t.y
            if (Math.abs(dx) <= 6 || Math.abs(dx) < Math.abs(dy)) return
            t.on = true
          }
          scrubAt(e)
        }}
        onPointerUp={(e) => {
          if (e.pointerType === "mouse") return
          touch.current = null
          setScrubT(null)
        }}
        onPointerLeave={(e) => {
          if (e.pointerType === "mouse") setScrubT(null)
        }}
        onPointerCancel={() => {
          touch.current = null
          setScrubT(null)
        }}
      >
        {[0, 25, 50, 75, 100].map((v) => (
          <g key={v}>
            {v > 0 ? <line className="grid" x1={M.l} x2={W - M.r} y1={y(v)} y2={y(v)} /> : null}
            <text className="tick" x={M.l - 10} y={y(v) + 4} textAnchor="end">
              {v}%
            </text>
          </g>
        ))}
        <line className="threshold" x1={M.l} x2={W - M.r} y1={y(0)} y2={y(0)} />
        <text className="tick" x={M.l} y={H - 6}>
          Now
        </text>
        {days.filter((t) => x(t) - M.l > 40).map((t) => (
          <g key={t}>
            <line className="grid" x1={x(t)} x2={x(t)} y1={y(0)} y2={y(0) + 4} />
            <text className="tick" x={x(t)} y={H - 6} textAnchor="middle">
              {weekday(new Date(t))}
            </text>
          </g>
        ))}
        {gain ? <path className="gain" d={gain} /> : null}
        <path className="ghost" d={path(ghost)} />
        <path className="series" d={path(active)} />
        {placed.map((m) => (
          <g key={`${m.t}-${m.label}`}>
            <line className="mark" x1={m.mx} x2={m.mx} y1={m.ly + 6} y2={y(0)} />
            {scrub ? null : (
              <text className="mark-lbl" x={m.mx + off(m.mx)} y={m.ly} textAnchor={anchor(m.mx)}>
                {m.label}
              </text>
            )}
          </g>
        ))}
        {dry && dryX !== null ? (
          <g>
            <line className="ghost" x1={dryX} x2={dryX} y1={dryLabelRow + 6} y2={y(0)} />
            {scrub ? null : (
              <text className="mark-lbl" x={dryX + off(dryX)} y={dryLabelRow} textAnchor={anchor(dryX)}>
                {dryLabel}
              </text>
            )}
            <circle className="dry" cx={dryX} cy={y(0)} r={4} />
          </g>
        ) : null}
        {scrub ? (
          <g className="scrub">
            <line x1={scrubX} x2={scrubX} y1={18} y2={y(0)} />
            <circle cx={scrubX} cy={y(scrub[1])} r={4} />
            <text className="mark-lbl" x={scrubX + off(scrubX)} y={12} textAnchor={anchor(scrubX)}>
              {scrubLabel}
            </text>
          </g>
        ) : null}
      </svg>
      <figcaption className="legend">
        <span>
          <i /> {scenario === "with" ? "With smart resets" : "Without resets"}
        </span>
        <span>
          <i className="g" /> {scenario === "with" ? "Without resets" : "With smart resets"}
        </span>
        {placed.length ? (
          <span>
            <i className="mk" /> Planned reset
          </span>
        ) : null}
        <span>
          <i className="th" /> API fallback
        </span>
      </figcaption>
    </figure>
  )
}
