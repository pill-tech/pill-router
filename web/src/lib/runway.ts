import type { Runway } from "../api/types"

/** Runs dry inside the horizon, covers the whole horizon, or has no usage to cover. */
export type RunwayState = "depletes" | "covers" | "idle"

const STATE_ORDER: Record<RunwayState, number> = { depletes: 0, covers: 1, idle: 2 }

function dryAt(r: Runway, withResets: boolean): string | null {
  return withResets ? r.runs_dry_at_with_resets : r.runs_dry_at
}

function daysOf(r: Runway, withResets: boolean): number {
  return withResets ? r.days_runway_with_resets : r.days_runway
}

/** Older routers omit `has_demand`; they are read as having demand. */
export function runwayState(r: Runway, withResets = false): RunwayState {
  if (r.has_demand === false) return "idle"
  return dryAt(r, withResets) ? "depletes" : "covers"
}

/** "3.8 days" when it runs dry, "14+ days" when it covers the horizon, null with no usage. */
export function runwayLabel(r: Runway, withResets = false): string | null {
  switch (runwayState(r, withResets)) {
    case "depletes":
      return `${daysOf(r, withResets).toFixed(1)} days`
    case "covers":
      return `${Math.round(r.horizon_days || daysOf(r, withResets))}+ days`
    case "idle":
      return null
  }
}

/** Providers that run dry first (soonest first), then those that cover the horizon, then those with no usage. */
export function sortRunway(list: Runway[], withResets = false): Runway[] {
  return [...list].sort(
    (a, b) =>
      STATE_ORDER[runwayState(a, withResets)] - STATE_ORDER[runwayState(b, withResets)] ||
      daysOf(a, withResets) - daysOf(b, withResets),
  )
}
