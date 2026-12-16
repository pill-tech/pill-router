import { useSyncExternalStore, type AnchorHTMLAttributes, type MouseEvent } from "react"
import { DEMO_VALUES } from "../api/client"

const subs = new Set<() => void>()
const subscribe = (fn: () => void) => {
  subs.add(fn)
  window.addEventListener("popstate", fn)
  return () => {
    subs.delete(fn)
    window.removeEventListener("popstate", fn)
  }
}

export function usePath(): string {
  return useSyncExternalStore(subscribe, () => window.location.pathname, () => "/")
}

export function useQuery(): URLSearchParams {
  const search = useSyncExternalStore(subscribe, () => window.location.search, () => "")
  return new URLSearchParams(search)
}

function withKeptParams(to: string): string {
  const [path, query = ""] = to.split("?")
  const keep = new URLSearchParams(query)
  const cur = new URLSearchParams(window.location.search)
  const demo = cur.get("demo")
  if (demo && DEMO_VALUES.includes(demo) && !keep.has("demo")) keep.set("demo", demo)
  const s = keep.toString()
  return s ? `${path}?${s}` : (path ?? "/")
}

export function navigate(to: string, opts: { replace?: boolean } = {}) {
  const href = withKeptParams(to)
  if (opts.replace) window.history.replaceState(null, "", href)
  else window.history.pushState(null, "", href)
  subs.forEach((fn) => fn())
  if (!opts.replace) window.scrollTo({ top: 0 })
}

export function Link({ to, onClick, ...rest }: AnchorHTMLAttributes<HTMLAnchorElement> & { to: string }) {
  const href = typeof window === "undefined" ? to : withKeptParams(to)
  return (
    <a
      {...rest}
      href={href}
      onClick={(e: MouseEvent<HTMLAnchorElement>) => {
        onClick?.(e)
        if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return
        e.preventDefault()
        navigate(to)
      }}
    />
  )
}
