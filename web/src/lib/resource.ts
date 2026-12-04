import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react"
import { get } from "../api/client"

let version = 0
const subs = new Set<() => void>()
export function invalidate() {
  version++
  subs.forEach((fn) => fn())
}
const subscribe = (fn: () => void) => {
  subs.add(fn)
  return () => subs.delete(fn)
}

export interface Resource<T> {
  data: T | undefined
  /** Last load error. Set alongside `data` when a refresh failed and stale data is still shown. */
  error: unknown
  loading: boolean
  updatedAt: Date | null
  reload: () => void
}

export function useResource<T>(path: string | null): Resource<T> {
  const v = useSyncExternalStore(subscribe, () => version, () => version)
  const [state, setState] = useState<{ data?: T; error?: unknown; loading: boolean; updatedAt: Date | null }>({
    loading: path !== null,
    updatedAt: null,
  })
  const [tick, setTick] = useState(0)
  const seq = useRef(0)
  useEffect(() => {
    if (path === null) return
    const id = ++seq.current
    setState((s) => ({ ...s, loading: true }))
    get<T>(path).then(
      (data) => {
        if (id === seq.current) setState({ data, error: undefined, loading: false, updatedAt: new Date() })
      },
      (error) => {
        if (id === seq.current) setState((s) => ({ ...s, error, loading: false }))
      }
    )
  }, [path, v, tick])
  const reload = useCallback(() => setTick((t) => t + 1), [])
  return { data: state.data, error: state.error, loading: state.loading, updatedAt: state.updatedAt, reload }
}

export function useNow(intervalMs = 30_000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), intervalMs)
    return () => clearInterval(t)
  }, [intervalMs])
  return now
}
