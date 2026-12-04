import { Suspense, lazy, useState, type ReactNode } from "react"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle, DialogTrigger } from "@ui-sdk/react/dialog"
import { isDemo, post } from "../api/client"
import type { Account } from "../api/types"
import { plural } from "../lib/format"
import { useResource } from "../lib/resource"
import { Link, usePath } from "../lib/router"
import type { Theme } from "../lib/theme"
import { Brand } from "./Brand"
import { Icon, type IconName } from "./Icon"
import { Button, Loading, Seg, notifyError } from "./ui"

// Each screen is its own chunk; only the one on screen loads.
const Overview = lazy(() => import("../views/Overview").then((m) => ({ default: m.Overview })))
const Resets = lazy(() => import("../views/Resets").then((m) => ({ default: m.Resets })))
const Routes = lazy(() => import("../views/Routes").then((m) => ({ default: m.Routes })))
const Accounts = lazy(() => import("../views/Accounts").then((m) => ({ default: m.Accounts })))
const Usage = lazy(() => import("../views/Usage").then((m) => ({ default: m.Usage })))
const Access = lazy(() => import("../views/Access").then((m) => ({ default: m.Access })))

interface NavItem {
  to: string
  label: string
  icon: IconName
  view: () => ReactNode
}

const PRIMARY: NavItem[] = [
  { to: "/", label: "Overview", icon: "overview", view: () => <Overview /> },
  { to: "/resets", label: "Resets", icon: "resets", view: () => <Resets /> },
  { to: "/routes", label: "Routes", icon: "routes", view: () => <Routes /> },
]
const SETUP: NavItem[] = [
  { to: "/accounts", label: "Accounts", icon: "accounts", view: () => <Accounts /> },
  { to: "/usage", label: "Usage", icon: "usage", view: () => <Usage /> },
  { to: "/access", label: "Access", icon: "access", view: () => <Access /> },
]
const ALL = [...PRIMARY, ...SETUP]

function current(path: string): NavItem {
  const clean = path.replace(/\/+$/, "") || "/"
  return ALL.find((n) => n.to === clean) ?? PRIMARY[0]!
}

function NavList({ path, attention, onNavigate }: { path: string; attention: number; onNavigate?: () => void }) {
  const active = current(path).to
  const item = (n: NavItem) => (
    <Link key={n.to} to={n.to} aria-current={active === n.to ? "page" : undefined} onClick={onNavigate}>
      <Icon name={n.icon} />
      {n.label}
      {n.to === "/accounts" && attention > 0 ? (
        <span className="count" aria-label={`${plural(attention, "account")} need attention`}>
          {attention}
        </span>
      ) : null}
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
              notifyError(e)
            }
          }}
        >
          Sign out
        </Button>
      ) : null}
    </div>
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
  const attention = list?.filter((a) => a.enabled && (a.needs_signin || a.validation_required)).length ?? 0
  const [menuOpen, setMenuOpen] = useState(false)

  return (
    <div className="shell">
      <a className="skip" href="#main">
        Skip to content
      </a>
      <aside className="side" aria-label="Sidebar">
        <Brand theme={theme} />
        <NavList path={path} attention={attention} />
        <Foot theme={theme} setTheme={setTheme} accounts={list} passwordMode={passwordMode} onSignedOut={onSignedOut} />
      </aside>

      <header className="topbar">
        <Brand theme={theme} />
        <span className="screen" aria-hidden="true">
          {page.label}
        </span>
        <Dialog open={menuOpen} onOpenChange={setMenuOpen}>
          <DialogTrigger className="menu-btn" aria-label="Menu">
            <Icon name="menu" />
          </DialogTrigger>
          <DialogBackdrop />
          <DialogContent className="navsheet">
            <div className="sheet-top">
              <DialogTitle className="sr-only">Menu</DialogTitle>
              <Brand theme={theme} />
              <DialogClose className="btn btn-icon btn-ghost" aria-label="Close menu" style={{ marginLeft: "auto" }}>
                <Icon name="close" />
              </DialogClose>
            </div>
            <NavList path={path} attention={attention} onNavigate={() => setMenuOpen(false)} />
            <Foot theme={theme} setTheme={setTheme} accounts={list} passwordMode={passwordMode} onSignedOut={onSignedOut} />
          </DialogContent>
        </Dialog>
      </header>

      <main className="main" id="main" tabIndex={-1}>
        <div className="col">
          <Suspense fallback={<Loading label={`Loading ${page.label}`} />}>{page.view()}</Suspense>
        </div>
      </main>
    </div>
  )
}
