import { useRef, useState, type KeyboardEvent } from "react"
import type { UsageSeries, UsageSeriesPoint } from "../api/types"
import { clock, dayMonth, ratioPct, usd, weekday } from "../lib/format"
import { useWidth } from "./ForecastChart"

export type UsageMetric = "requests" | "value"

const M = { l: 44, r: 40, t: 12, b: 26 }
/** Tonal steps of ink for the stacked series, darkest first; `other` sits on the faintest. */
const TONES = [0.92, 0.72, 0.56, 0.44, 0.34, 0.26, 0.2, 0.15]

const metricOf = (m: UsageMetric) => (v: { requests: number; api_equiv_usd: number }) => (m === "requests" ? v.requests : v.api_equiv_usd)

function fmt(m: UsageMetric, v: number): string {
  return m === "requests" ? v.toLocaleString("en-US") : usd(v)
}

function bucketLabel(s: UsageSeries, p: UsageSeriesPoint, now: number): string {
  const d = new Date(p.t)
  if (s.bucket_kind === "day") return `${weekday(d)} ${dayMonth(p.t)}`
  const sameDay = d.toDateString() === new Date(now).toDateString()
  return sameDay ? clock(p.t) : `${weekday(d)} ${clock(p.t)}`
}

export function bucketReadout(s: UsageSeries, p: UsageSeriesPoint, now: number): string {
  return [
    bucketLabel(s, p, now),
    `${p.requests.toLocaleString("en-US")} requests`,
    `${usd(p.api_equiv_usd)} at API prices`,
    p.actual_api_usd > 0 ? `${usd(p.actual_api_usd)} paid` : null,
    p.requests > 0 ? `${ratioPct(p.cache_hit_rate)} cache hit` : null,
  ]
    .filter(Boolean)
    .join(" · ")
}

/** Stacked bars per hour or day, one tone per series, with the cache-hit rate drawn over them. */
export function UsageChart({ series, metric, now, title }: { series: UsageSeries; metric: UsageMetric; now: number; title: string }) {
  const [ref, measured] = useWidth<HTMLDivElement>(900)
  const [idx, setIdx] = useState<number | null>(null)
  const W = Math.max(300, measured)
  const H = W < 560 ? 180 : 220
  const IW = W - M.l - M.r
  const IH = H - M.t - M.b
  const pts = series.points
  const n = Math.max(1, pts.length)
  const cell = IW / n
  const val = metricOf(metric)
  const keys = series.series_keys.map((k) => k.key)
  const max = Math.max(...pts.map((p) => val(p)), 0)
  const top = max > 0 ? max * 1.08 : 1
  const y = (v: number) => M.t + IH - (v / top) * IH
  const yr = (r: number) => M.t + IH - Math.max(0, Math.min(1, r)) * IH
  const tone = (k: string, i: number) => (k === "other" ? 0.1 : (TONES[i] ?? 0.12))
  const hatchId = useRef(`u-${Math.random().toString(36).slice(2, 8)}`).current
  let cacheLine = ""
  let drawing = false
  pts.forEach((p, i) => {
    if (p.requests <= 0) {
      drawing = false
      return
    }
    cacheLine += `${drawing ? "L" : "M"}${(M.l + i * cell + cell / 2).toFixed(1)},${yr(p.cache_hit_rate).toFixed(1)}`
    drawing = true
  })
  const cur = idx === null ? null : pts[idx]
  const step = Math.max(1, Math.round(n / (W < 560 ? 4 : 8)))

  const onKey = (e: KeyboardEvent<HTMLDivElement>) => {
    const at = idx ?? -1
    let next: number | null = null
    if (e.key === "ArrowRight") next = Math.min(n - 1, at + 1)
    else if (e.key === "ArrowLeft") next = Math.max(0, at <= 0 ? 0 : at - 1)
    else if (e.key === "Home") next = 0
    else if (e.key === "End") next = n - 1
    if (next !== null) {
      e.preventDefault()
      setIdx(next)
    }
  }
  const pick = (clientX: number, el: Element) => {
    const r = el.getBoundingClientRect()
    const px = ((clientX - r.left) / Math.max(1, r.width)) * W
    setIdx(Math.max(0, Math.min(n - 1, Math.floor((px - M.l) / cell))))
  }

  return (
    <div className="chart uchart" ref={ref}>
      <div className="readout num" aria-hidden="true">
        {cur ? bucketReadout(series, cur, now) : `${series.bucket_kind === "hour" ? "Hourly" : "Daily"}; move across the bars for any ${series.bucket_kind}`}
      </div>
      <div
        className="scrubber"
        tabIndex={0}
        role="slider"
        aria-label={title}
        aria-valuemin={0}
        aria-valuemax={n - 1}
        aria-valuenow={idx ?? 0}
        aria-valuetext={pts.length ? bucketReadout(series, cur ?? pts[pts.length - 1]!, now) : "No data"}
        onKeyDown={onKey}
        onBlur={() => setIdx(null)}
      >
        <svg
          viewBox={`0 0 ${W} ${H}`}
          aria-hidden="true"
          onPointerMove={(e) => pick(e.clientX, e.currentTarget)}
          onPointerDown={(e) => pick(e.clientX, e.currentTarget)}
          onPointerLeave={(e) => {
            if (e.pointerType !== "touch") setIdx(null)
          }}
        >
          <defs>
            <pattern id={hatchId} patternUnits="userSpaceOnUse" width="5" height="5" patternTransform="rotate(45)">
              <line className="hatch-ln" x1="0" y1="0" x2="0" y2="5" />
            </pattern>
          </defs>
          {[0, 0.5, 1].map((f) => (
            <g key={f}>
              <line className="grid" x1={M.l} x2={W - M.r} y1={M.t + IH - f * IH} y2={M.t + IH - f * IH} />
              <text className="tick" x={M.l - 8} y={M.t + IH - f * IH + 4} textAnchor="end">
                {metric === "requests" ? Math.round(top * f).toLocaleString("en-US") : usd(top * f, 0)}
              </text>
              <text className="tick" x={W - M.r + 6} y={M.t + IH - f * IH + 4}>
                {Math.round(f * 100)}%
              </text>
            </g>
          ))}
          {pts.map((p, i) => {
            let acc = 0
            return (
              <g key={p.t} className={idx === i ? "ubar on" : "ubar"}>
                {keys.map((k, ki) => {
                  const v = val(p.values[k] ?? { requests: 0, api_equiv_usd: 0 })
                  if (v <= 0) return null
                  const y0 = y(acc)
                  acc += v
                  const y1 = y(acc)
                  const api = k.startsWith("api:")
                  return (
                    <rect
                      key={k}
                      className={api ? "useg useg-api" : "useg"}
                      x={M.l + i * cell + (cell > 4 ? 1 : 0)}
                      width={Math.max(0.5, cell - (cell > 4 ? 2 : 0))}
                      y={y1}
                      height={Math.max(0.5, y0 - y1)}
                      style={api ? undefined : { fillOpacity: tone(k, ki) }}
                      fill={api ? `url(#${hatchId})` : undefined}
                    />
                  )
                })}
              </g>
            )
          })}
          {cacheLine ? <path className="cache-ln" d={cacheLine} /> : null}
          {pts.map((p, i) =>
            i % step === 0 ? (
              <text key={`t${p.t}`} className="tick" x={M.l + i * cell + cell / 2} y={H - 6} textAnchor="middle">
                {series.bucket_kind === "day" ? dayMonth(p.t) : clock(p.t)}
              </text>
            ) : null,
          )}
          {cur && idx !== null ? <line className="scrub-ln" x1={M.l + idx * cell + cell / 2} x2={M.l + idx * cell + cell / 2} y1={M.t} y2={M.t + IH} /> : null}
        </svg>
      </div>
      <div className="legend">
        {series.series_keys.map((k, i) => (
          <span key={k.key}>
            <i className={k.key.startsWith("api:") ? "sw sw-api" : "sw"} style={k.key.startsWith("api:") ? undefined : { opacity: tone(k.key, i) }} />
            {k.label} <b className="num">{fmt(metric, val(k))}</b>
          </span>
        ))}
        <span>
          <i />
          Cache hit
        </span>
      </div>
    </div>
  )
}
