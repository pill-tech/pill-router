import { useLayoutEffect, useRef, useState, type KeyboardEvent, type PointerEvent } from "react"
import type { AccountSwimlane, ForecastEventKind, HourOutcome, HourPoint, LaneState } from "../api/types"
import { clock, dayMonth, pct, usd, weekday, when } from "../lib/format"
import { EstChip } from "./Capacity"

const HOUR = 3_600_000

export function useWidth<T extends HTMLElement>(fallback: number) {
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

export const OUTCOME_WORD: Record<HourOutcome, string> = {
  covered: "Covered",
  tight: "Tight",
  paid_api: "Paid API",
  outage: "Unserved",
  idle: "Idle",
}

export const LANE_WORD: Record<LaneState, string> = {
  ready: "Ready",
  waiting_5h: "Waiting on 5h",
  week_spent: "Week spent",
  inactive: "Not in use",
  locked: "Locked",
}

/** Legend order. A `Record` so a new lane state fails to compile until it is ordered here. */
const LANE_RANK: Record<LaneState, number> = { ready: 0, waiting_5h: 1, week_spent: 2, locked: 3, inactive: 4 }
const LANE_ORDER = (Object.keys(LANE_RANK) as LaneState[]).sort((a, b) => LANE_RANK[a] - LANE_RANK[b])

export const EVENT_WORD: Record<ForecastEventKind, string> = {
  reset_5h: "5h window refills",
  reset_7d: "Week refills",
  grant_redeem: "Banked reset used",
  grant_expire: "Banked reset expires",
  exhaust_5h: "5h window fills",
  exhaust_7d: "Week runs out",
}

const MONTH_EVENT: Partial<Record<ForecastEventKind, string>> = { reset_7d: "Month refills", exhaust_7d: "Month runs out" }

/** What an event is called, by the long window of the plan it is about. */
export function eventWord(e: { kind: ForecastEventKind; monthly?: boolean }): string {
  return (e.monthly && MONTH_EVENT[e.kind]) || EVENT_WORD[e.kind]
}

/** What a lane's state is called; `lanes`: every account it stands for, which may differ in their long window. */
export function laneWord(state: LaneState, lanes: Array<Pick<AccountSwimlane, "monthly">>): string {
  const months = lanes.filter((l) => l.monthly).length
  if (state !== "week_spent" || months === 0) return LANE_WORD[state] ?? state
  return months === lanes.length ? "Month spent" : "Quota spent"
}

/**
 * What the dashed line compares against. `resets`: the live plan with and without its planned resets. `preview`:
 * a what-if with a previewed reset, against the same what-if without it. `none`: a what-if with no reset to
 * compare, which draws one line only.
 */
export type ChartCompare = "resets" | "preview" | "none"

const WITHOUT_WORD: Record<Exclude<ChartCompare, "none">, string> = { resets: "without resets", preview: "without this reset" }

/** One-line readout of an hour: time, usable share, demand, outcome and account counts. */
export function hourReadout(p: HourPoint, now: number, compare: ChartCompare = "resets"): string {
  return [
    when(p.t, now),
    `${pct(p.usable_pct_with)} usable`,
    compare !== "none" && p.usable_pct_without !== p.usable_pct_with ? `${pct(p.usable_pct_without)} ${WITHOUT_WORD[compare]}` : null,
    `${usd(p.demand_usd)} demand`,
    OUTCOME_WORD[p.outcome_with],
    `${p.ready_count_with} ready · ${p.waiting_5h_count_with} waiting · ${p.spent_count_with} spent`,
  ]
    .filter(Boolean)
    .join(" · ")
}

/** True when resets change the usable line anywhere on the horizon. */
export function resetsDiffer(points: HourPoint[]): boolean {
  return points.some((p) => Math.abs(p.usable_pct_with - p.usable_pct_without) >= 0.5)
}

export interface ChartMark {
  t: string
  label: string
}

const M = { l: 40, r: 12, t: 16, b: 26 }
const STRIP_H = 10
const STRIP_GAP = 8

interface Axis {
  t0: number
  t1: number
  x: (t: number) => number
  IW: number
}

function makeAxis(points: HourPoint[], W: number): Axis {
  const t0 = Date.parse(points[0]!.t)
  const t1 = Date.parse(points[points.length - 1]!.t) + HOUR
  const IW = W - M.l - M.r
  return { t0, t1, IW, x: (t) => M.l + ((t - t0) / Math.max(1, t1 - t0)) * IW }
}

function ticks(axis: Axis, horizonHours: number): Array<{ t: number; label: string }> {
  const out: Array<{ t: number; label: string }> = []
  if (horizonHours <= 48) {
    const step = horizonHours <= 24 ? 6 : 12
    const start = Math.ceil(axis.t0 / (step * HOUR)) * step * HOUR
    for (let t = start; t < axis.t1; t += step * HOUR) out.push({ t, label: clock(new Date(t)) })
  } else {
    const d = new Date(axis.t0)
    d.setHours(24, 0, 0, 0)
    const every = horizonHours > 200 ? 2 : 1
    for (let i = 0, t = d.getTime(); t < axis.t1; t += 24 * HOUR, i++) {
      if (i % every) continue
      out.push({ t, label: every > 1 ? dayMonth(new Date(t).toISOString()) : weekday(new Date(t)) })
    }
  }
  return out
}

function Hatch({ id }: { id: string }) {
  return (
    <pattern id={id} patternUnits="userSpaceOnUse" width="5" height="5" patternTransform="rotate(45)">
      <line className="hatch-ln" x1="0" y1="0" x2="0" y2="5" />
    </pattern>
  )
}

/**
 * Usable capacity over the horizon with resets (Signal) and without (dashed), the hourly outcome strip on the
 * same time axis, and a scrubber driven by pointer, touch or the arrow keys.
 */
export function ForecastChart({
  points,
  horizonHours,
  marks,
  title,
  now,
  compare = "resets",
  estimated = false,
}: {
  points: HourPoint[]
  horizonHours: number
  marks: ChartMark[]
  title: string
  now: number
  compare?: ChartCompare
  /** The charted pool rests partly on estimated Team quota. */
  estimated?: boolean
}) {
  const [ref, measured] = useWidth<HTMLDivElement>(900)
  const [idx, setIdx] = useState<number | null>(null)
  const touch = useRef<{ x: number; y: number; on: boolean } | null>(null)
  const W = Math.max(300, measured)
  const narrow = W < 560
  const PH = narrow ? 170 : 220
  const H = M.t + PH + STRIP_GAP + STRIP_H + M.b
  const axis = makeAxis(points, W)
  const y = (v: number) => M.t + (1 - Math.max(0, Math.min(100, v)) / 100) * PH
  const cx = (p: HourPoint) => axis.x(Date.parse(p.t) + HOUR / 2)
  const line = (get: (p: HourPoint) => number) => points.map((p, i) => `${i ? "L" : "M"}${cx(p).toFixed(1)},${y(get(p)).toFixed(1)}`).join("")
  // A what-if with no reset to compare draws one line: there is no "with resets" in it.
  const differ = compare !== "none" && resetsDiffer(points)
  const maxDemand = Math.max(...points.map((p) => p.demand_usd), 0)
  const stripY = M.t + PH + STRIP_GAP
  const cell = axis.IW / points.length
  const hatchId = useRef(`h-${Math.random().toString(36).slice(2, 8)}`).current
  const cur = idx === null ? null : points[Math.max(0, Math.min(points.length - 1, idx))]!

  const pick = (clientX: number, el: Element) => {
    const r = el.getBoundingClientRect()
    const px = ((clientX - r.left) / Math.max(1, r.width)) * W
    const i = Math.floor((px - M.l) / cell)
    setIdx(Math.max(0, Math.min(points.length - 1, i)))
  }
  const onMove = (e: PointerEvent<SVGSVGElement>) => {
    if (e.pointerType === "touch") {
      const t = touch.current
      if (!t) return
      if (!t.on && Math.abs(e.clientX - t.x) > 8 && Math.abs(e.clientX - t.x) > Math.abs(e.clientY - t.y)) t.on = true
      if (!t.on) return
    }
    pick(e.clientX, e.currentTarget)
  }
  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const last = points.length - 1
    const step = e.shiftKey ? 6 : 1
    let next: number | null = null
    // From rest, the first arrow lands on the current hour.
    if (idx === null && (e.key === "ArrowRight" || e.key === "ArrowLeft")) next = 0
    else if (e.key === "ArrowRight") next = Math.min(last, (idx ?? 0) + step)
    else if (e.key === "ArrowLeft") next = Math.max(0, (idx ?? 0) - step)
    else if (e.key === "Home") next = 0
    else if (e.key === "End") next = last
    else if (e.key === "Escape") {
      setIdx(null)
      return
    }
    if (next !== null) {
      e.preventDefault()
      setIdx(next)
    }
  }

  return (
    <div className="chart fchart" ref={ref}>
      <div className="readout num" aria-hidden="true">
        {cur ? hourReadout(cur, now, compare) : "Move across the chart for any hour"}
      </div>
      <div
        className="scrubber"
        tabIndex={0}
        role="slider"
        aria-label={title}
        aria-valuemin={0}
        aria-valuemax={points.length - 1}
        aria-valuenow={idx ?? 0}
        aria-valuetext={cur ? hourReadout(cur, now, compare) : hourReadout(points[0]!, now, compare)}
        onKeyDown={onKey}
        onBlur={() => setIdx(null)}
      >
        <svg
          viewBox={`0 0 ${W} ${H}`}
          aria-hidden="true"
          onPointerDown={(e) => {
            if (e.pointerType === "touch") touch.current = { x: e.clientX, y: e.clientY, on: false }
            else pick(e.clientX, e.currentTarget)
          }}
          onPointerMove={onMove}
          onPointerUp={() => {
            touch.current = null
          }}
          onPointerLeave={(e) => {
            if (e.pointerType !== "touch") setIdx(null)
          }}
        >
          <defs>
            <Hatch id={hatchId} />
          </defs>
          {[0, 50, 100].map((v) => (
            <g key={v}>
              <line className="grid" x1={M.l} x2={W - M.r} y1={y(v)} y2={y(v)} />
              <text className="tick" x={M.l - 8} y={y(v) + 4} textAnchor="end">
                {v}%
              </text>
            </g>
          ))}
          {maxDemand > 0
            ? points.map((p, i) =>
                p.demand_usd > 0 ? (
                  <rect key={`d${i}`} className="demand" x={M.l + i * cell} width={Math.max(1, cell - 1)} y={M.t + PH - (p.demand_usd / maxDemand) * (PH * 0.22)} height={(p.demand_usd / maxDemand) * (PH * 0.22)} />
                ) : null,
              )
            : null}
          {marks.map((m) => {
            const t = Date.parse(m.t)
            if (t < axis.t0 || t > axis.t1) return null
            const mx = axis.x(t)
            return (
              <g key={`${m.t}-${m.label}`}>
                <line className="mark" x1={mx} x2={mx} y1={M.t} y2={M.t + PH} />
                <title>{m.label}</title>
              </g>
            )
          })}
          {differ ? <path className="ghost" d={line((p) => p.usable_pct_without)} /> : null}
          <path className="series" d={line((p) => p.usable_pct_with)} />
          {points.map((p, i) => (
            <rect key={`o${i}`} className={`oc oc-${p.outcome_with}`} x={M.l + i * cell} y={stripY} width={Math.max(0.5, cell - (cell > 3 ? 1 : 0))} height={STRIP_H} fill={p.outcome_with === "tight" ? `url(#${hatchId})` : undefined} />
          ))}
          {ticks(axis, horizonHours).map((tk) => (
            <text key={tk.t} className="tick" x={axis.x(tk.t)} y={H - 6} textAnchor="middle">
              {tk.label}
            </text>
          ))}
          {cur ? (
            <g className="scrub">
              <line x1={cx(cur)} x2={cx(cur)} y1={M.t} y2={stripY + STRIP_H} />
              <circle cx={cx(cur)} cy={y(cur.usable_pct_with)} r={4} />
            </g>
          ) : null}
        </svg>
      </div>
      <div className="legend">
        <span>
          <i />
          {compare === "none" ? "Usable" : compare === "preview" ? "Usable, with this reset" : "Usable, with resets"}
          {estimated ? <EstChip /> : null}
        </span>
        {differ ? (
          <span>
            <i className="g" />
            {compare === "preview" ? "Without this reset" : "Without resets"}
          </span>
        ) : null}
        {maxDemand > 0 ? (
          <span>
            <i className="dm" />
            Demand
          </span>
        ) : null}
        {(["covered", "tight", "paid_api", "outage", "idle"] as HourOutcome[])
          .filter((o) => points.some((p) => p.outcome_with === o))
          .map((o) => (
            <span key={o}>
              <i className={`ocl oc-${o}`} />
              {OUTCOME_WORD[o]}
            </span>
          ))}
      </div>
    </div>
  )
}

/** Each account's states over the horizon, aligned to the chart's time axis. */
export function Swimlanes({ lanes, points, horizonHours, now }: { lanes: AccountSwimlane[]; points: HourPoint[]; horizonHours: number; now: number }) {
  const [ref, measured] = useWidth<HTMLDivElement>(900)
  const W = Math.max(300, measured)
  const axis = makeAxis(points, W)
  const LANE = 12
  const ROW = 30
  const H = lanes.length * ROW + 20
  const hatchId = useRef(`l-${Math.random().toString(36).slice(2, 8)}`).current
  const clampX = (t: number) => Math.max(M.l, Math.min(W - M.r, axis.x(t)))
  return (
    <div className="chart lanes" ref={ref}>
      <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label={`${lanes.length} accounts over the next ${horizonHours} hours`}>
        <defs>
          <Hatch id={hatchId} />
        </defs>
        {lanes.map((l, i) => {
          const top = i * ROW
          return (
            <g key={`${l.account_id}:${l.group ?? ""}`}>
              <text className="lane-lbl" x={M.l} y={top + 11}>
                {l.account_label}
                {l.estimated ? <tspan className="lane-est"> est.</tspan> : null}
              </text>
              {l.segments.map((s, j) => {
                const x0 = clampX(Date.parse(s.start_t))
                const x1 = clampX(Date.parse(s.end_t))
                if (x1 - x0 <= 0) return null
                return (
                  <rect key={j} className={`ln ln-${s.state}`} x={x0} y={top + 15} width={Math.max(0.5, x1 - x0 - 1)} height={LANE} fill={s.state === "waiting_5h" ? `url(#${hatchId})` : undefined}>
                    <title>{`${l.account_label}${l.estimated ? " (estimated)" : ""}: ${laneWord(s.state, [l])} ${when(s.start_t, now)} to ${when(s.end_t, now)}`}</title>
                  </rect>
                )
              })}
              {l.events
                .filter((e) => e.kind === "reset_7d" || e.kind === "grant_redeem" || e.kind === "reset_5h")
                .map((e, j) => {
                  const ex = axis.x(Date.parse(e.at))
                  if (ex < M.l || ex > W - M.r) return null
                  return (
                    <line key={`e${j}`} className={e.kind === "grant_redeem" ? "ev ev-grant" : "ev"} x1={ex} x2={ex} y1={top + 13} y2={top + 15 + LANE + 2}>
                      <title>{`${eventWord(e)} ${when(e.at, now)}`}</title>
                    </line>
                  )
                })}
            </g>
          )
        })}
      </svg>
      <div className="legend">
        {LANE_ORDER
          .filter((s) => lanes.some((l) => l.segments.some((g) => g.state === s)))
          .map((s) => (
            <span key={s}>
              <i className={`lnl ln-${s}`} />
              {laneWord(s, lanes.filter((l) => l.segments.some((g) => g.state === s)))}
            </span>
          ))}
        <span>
          <i className="mk" />
          Refill or reset
        </span>
      </div>
    </div>
  )
}
