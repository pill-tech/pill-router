import { Component, Suspense, lazy, useState, type ReactNode } from "react"
import { Drawer, DrawerBackdrop, DrawerContent, DrawerTitle, DrawerTrigger } from "@ui-sdk/react/drawer"
import { ApiError, errorMessage, isDemo, post } from "../api/client"
import type { Account } from "../api/types"
import { plural } from "../lib/format"
import { isUnhealthy } from "../lib/health"
import { useResource } from "../lib/resource"
import { pwa, usePwa } from "../lib/pwa"
import { Link, usePath } from "../lib/router"
import type { Theme } from "../lib/theme"
import { Brand } from "./Brand"
import { Icon, type IconName } from "./Icon"
import { Button, Loading, Seg, notifyError } from "./ui"

// Each screen is its own chunk; only the one on screen loads.
const Overview = lazy(() => import("../views/Overview").then((m) => ({ default: m.Overview })))
const Forecast = lazy(() => import("../views/Forecast").then((m) => ({ default: m.Forecast })))
const Routes = lazy(() => import("../views/Routes").then((m) => ({ default: m.Routes })))
const Accounts = lazy(() => import("../views/Accounts").then((m) => ({ default: m.Accounts })))
const Usage = lazy(() => import("../views/Usage").then((m) => ({ default: m.Usage })))
const Access = lazy(() => import("../views/Access").then((m) => ({ default: m.Access })))

// A screen chunk that can't load (offline, or a newer build replaced it) gets a way back instead of a blank page.
export class RouteErrorBoundary extends Component<{ label: string; children: ReactNode; onReload?: () => void }, { failed: boolean }> {
  state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  render() {
    if (!this.state.failed) return this.props.children
    const reload = this.props.onReload ?? (() => window.location.reload())
    return (
      <div className="err" role="alert">
        <span className="dot" />
        <span className="msg">Couldn't load {this.props.label}.</span>
        <Button className="btn btn-sm" onClick={reload}>
          Reload
        </Button>
      </div>
    )
  }
}

interface NavItem {
  to: string
  label: string
  icon: IconName
  view: () => ReactNode
}

const PRIMARY: NavItem[] = [
  { to: "/", label: "Overview", icon: "overview", view: () => <Overview /> },
  { to: "/forecast", label: "Forecast", icon: "resets", view: () => <Forecast /> },
  { to: "/routes", label: "Routes", icon: "routes", view: () => <Routes /> },
]
const SETUP: NavItem[] = [
  { to: "/accounts", label: "Accounts", icon: "accounts", view: () => <Accounts /> },
  { to: "/usage", label: "Usage", icon: "usage", view: () => <Usage /> },
  { to: "/access", label: "Access", icon: "access", view: () => <Access /> },
]
const ALL = [...PRIMARY, ...SETUP]
// The phone tab bar keeps the four screens people check most within thumb reach; the rest sit under More.
const TABS = ["/", "/forecast", "/accounts", "/routes"].map((to) => ALL.find((n) => n.to === to)!)
const MORE = ALL.filter((n) => !TABS.includes(n))

/** Old paths that still open a screen under its new name. */
const ALIASES: Record<string, string> = { "/resets": "/forecast" }

function current(path: string): NavItem {
  const clean = path.replace(/\/+$/, "") || "/"
  const to = ALIASES[clean] ?? clean
  return ALL.find((n) => n.to === to) ?? PRIMARY[0]!
}

function AttentionCount({ n }: { n: number }) {
  return n > 0 ? (
    <span className="count" aria-label={`${plural(n, "account")} need attention`}>
      {n}
    </span>
  ) : null
}

function NavList({ path, attention }: { path: string; attention: number }) {
  const active = current(path).to
  const item = (n: NavItem) => (
    <Link key={n.to} to={n.to} aria-current={active === n.to ? "page" : undefined}>
      <Icon name={n.icon} />
      {n.label}
      {n.to === "/accounts" ? <AttentionCount n={attention} /> : null}
    </Link>
  )
  return (
    <nav className="nav" aria-label="Main">
      {PRIMARY.map(item)}
      <div className="nav-grp" aria-hidden="true">
        Setup
      </div>
      {SETUP.map(item)}
    </nav>
  )
}

function Foot({
  theme,
  setTheme,
  accounts,
  passwordMode,
  onSignedOut,
}: {
  theme: Theme
  setTheme: (t: Theme) => void
  accounts: Account[] | undefined
  passwordMode: boolean
  onSignedOut: (why?: string) => void
}) {
  return (
    <div className="side-foot">
      <Seg
        label="Theme"
        size="sm"
        value={theme}
        onChange={setTheme}
        items={[
          { value: "dark", label: "Dark" },
          { value: "light", label: "Light" },
        ]}
      />
      <div className="meta">
        <span>{window.location.host || "pill-router"}</span>
        {accounts ? <span>{plural(accounts.length, "account")}</span> : null}
        {isDemo ? <span>Demo data</span> : null}
      </div>
      {passwordMode ? (
        <Button
          className="btn btn-sm btn-line"
          onClick={async () => {
            try {
              await post("/api/auth/logout")
              onSignedOut()
            } catch (e) {
              // The router's own 500: the session is over, but the sign-out could not be saved.
              // Anything else (no network, a refusal, a proxy in front) leaves this tab signed in.
              if (e instanceof ApiError && e.status === 500 && e.kind === "internal_error") onSignedOut(errorMessage(e))
              else notifyError(e)
            }
          }}
        >
          Sign out
        </Button>
      ) : null}
    </div>
  )
}

function PwaStatus() {
  const { offline, updateReady } = usePwa()
  return (
    <div className="pwa-status" role="status">
      {offline ? (
        <span className="tag tag-line">
          <span className="dot" />
          Offline
        </span>
      ) : null}
      {updateReady ? (
        <span className="update">
          Update ready
          <Button className="btn btn-sm btn-inv" onClick={() => pwa().applyUpdate()}>
            Reload
          </Button>
        </span>
      ) : null}
    </div>
  )
}

function TabBar({
  path,
  attention,
  theme,
  setTheme,
  accounts,
  passwordMode,
  onSignedOut,
}: {
  path: string
  attention: number
  theme: Theme
  setTheme: (t: Theme) => void
  accounts: Account[] | undefined
  passwordMode: boolean
  onSignedOut: (why?: string) => void
}) {
  const [open, setOpen] = useState(false)
  const active = current(path).to
  const inMore = MORE.some((n) => n.to === active)
  return (
    <nav className="tabbar" aria-label="Primary">
      {TABS.map((n) => (
        <Link key={n.to} to={n.to} className="tab" aria-current={active === n.to ? "page" : undefined}>
          <span className="tab-ic">
            <Icon name={n.icon} />
          </span>
          <span className="tab-lbl">{n.label}</span>
          {n.to === "/accounts" ? <AttentionCount n={attention} /> : null}
        </Link>
      ))}
      <Drawer side="bottom" open={open} onOpenChange={setOpen}>
        <DrawerTrigger className="tab" data-active={inMore ? "" : undefined}>
          <span className="tab-ic">
            <Icon name="more" />
          </span>
          <span className="tab-lbl">More</span>
        </DrawerTrigger>
        <DrawerBackdrop className="more-backdrop" />
        <DrawerContent className="more-sheet">
          <div className="grip" aria-hidden="true" />
          <DrawerTitle className="sr-only">More</DrawerTitle>
          <nav className="nav" aria-label="More">
            {MORE.map((n) => (
              <Link key={n.to} to={n.to} aria-current={active === n.to ? "page" : undefined} onClick={() => setOpen(false)}>
                <Icon name={n.icon} />
                {n.label}
              </Link>
            ))}
          </nav>
          <Foot theme={theme} setTheme={setTheme} accounts={accounts} passwordMode={passwordMode} onSignedOut={onSignedOut} />
        </DrawerContent>
      </Drawer>
    </nav>
  )
}

export function Shell({
  theme,
  setTheme,
  passwordMode,
  onSignedOut,
}: {
  theme: Theme
  setTheme: (t: Theme) => void
  passwordMode: boolean
  onSignedOut: (why?: string) => void
}) {
  const path = usePath()
  const page = current(path)
  const accounts = useResource<{ accounts: Account[] }>("/api/accounts")
  const list = accounts.data?.accounts
  // Each account once, whether it needs a sign-in, a verification, or stopped serving.
  const attention = list?.filter((a) => a.enabled && (a.needs_signin || a.validation_required || isUnhealthy(a))).length ?? 0

  return (
    <div className="shell">
      <a className="skip" href="#main">
        Skip to content
      </a>
      <aside className="side" aria-label="Sidebar">
        <Brand theme={theme} />
        <NavList path={path} attention={attention} />
        <PwaStatus />
        <Foot theme={theme} setTheme={setTheme} accounts={list} passwordMode={passwordMode} onSignedOut={onSignedOut} />
      </aside>

      <header className="topbar">
        <Brand theme={theme} />
        <span className="screen" aria-hidden="true">
          {page.label}
        </span>
        <PwaStatus />
      </header>

      <main className="main" id="main" tabIndex={-1}>
        <div className="col">
          <RouteErrorBoundary key={path} label={page.label}>
            <Suspense fallback={<Loading label={`Loading ${page.label}`} />}>{page.view()}</Suspense>
          </RouteErrorBoundary>
        </div>
      </main>

      <TabBar
        path={path}
        attention={attention}
        theme={theme}
        setTheme={setTheme}
        accounts={list}
        passwordMode={passwordMode}
        onSignedOut={onSignedOut}
      />
    </div>
  )
}
