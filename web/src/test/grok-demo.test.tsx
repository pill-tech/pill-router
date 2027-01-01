import { render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterAll, beforeAll, describe, expect, onTestFinished, test, vi } from "vitest"
import { isDemo } from "../api/client"
import { GROK_QA, SLOW_SWITCH, demoFetch } from "../api/demo"
import type { Account, AccountHealth, OverviewResponse, PoolCapacitySnapshot } from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { AccountRow } from "../components/Capacity"
import { capacityFor, deriveAccountCapacity, isExcluded } from "../lib/capacity"
import { directProblem } from "../lib/format"
import { Accounts } from "../views/Accounts"
import { Overview, overviewAlerts } from "../views/Overview"
import { showList } from "./fetch-demo"

// Hoisted above the imports: the demo loads under `?demo=grok`, as in the browser.
vi.hoisted(() => window.history.replaceState(null, "", "/?demo=grok"))

/** The accounts the router tries for each of its busiest Grok models, in order, as the overview then gives them. */
const tried = vi.hoisted(() => ({ models: [] as string[][] }))
vi.mock("../api/demo", async (orig) => {
  const demo = await orig<typeof import("../api/demo")>()
  const target = (id: string) => ({ target: `acct:${id}`, kind: "subscription", account_id: id, label: id, provider: "grok" })
  const entry = (ids: string[], i: number) => ({ model: `grok-${i}`, resolved: `grok-${i}`, next: target(ids[0]!), alternates: ids.slice(1).map(target), skipped: [] })
  const demoFetch: typeof demo.demoFetch = async <T,>(...args: Parameters<typeof demo.demoFetch>) => {
    const r = await demo.demoFetch<T>(...args)
    return tried.models.length && args[1] === "/api/overview" ? { ...r, next_up: tried.models.map(entry) } : r
  }
  return { ...demo, demoFetch }
})

beforeAll(() => {
  SLOW_SWITCH.ms = 0
})
afterAll(() => window.history.replaceState(null, "", "/"))

async function account(id: string): Promise<Account> {
  const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
  return accounts.find((a) => a.id === id)!
}

describe("the ?demo=grok QA scenario", () => {
  test("has a Grok account in each state of the direct connection", async () => {
    expect(isDemo).toBe(true)
    expect(await account(GROK_QA.off)).toMatchObject({ http_oauth_enabled: false, status: "active", last_error: null })
    expect(await account(GROK_QA.on)).toMatchObject({ http_oauth_enabled: true, status: "active", last_error: null })
    expect(await account(GROK_QA.oldCli)).toMatchObject({ http_oauth_enabled: true, status: "error", needs_signin: false, direct_problem: "cli_too_old" })
    expect(await account(GROK_QA.badFile)).toMatchObject({ http_oauth_enabled: true, status: "error", needs_signin: false, direct_problem: "bad_sign_in_file" })
  })

  test("the reason goes with the direct connection, and comes back with it", async () => {
    const path = `/api/accounts/${GROK_QA.oldCli}`
    await demoFetch("PATCH", path, { http_oauth_enabled: false })
    expect(await account(GROK_QA.oldCli)).toMatchObject({ status: "active", last_error: null })
    await demoFetch("PATCH", path, { http_oauth_enabled: true })
    expect((await account(GROK_QA.oldCli)).status).toBe("error")
  })

  test("one account's switch never saves", async () => {
    await expect(demoFetch("PATCH", `/api/accounts/${GROK_QA.unsaved}`, { http_oauth_enabled: true })).rejects.toMatchObject({ kind: "network" })
    expect((await account(GROK_QA.unsaved)).http_oauth_enabled).toBe(false)
  })
})

function openDrawer(a: Account) {
  const now = Date.now()
  render(<AccountDrawer account={a} cap={deriveAccountCapacity(a, now)} now={now} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
  return screen.findByRole("switch", { name: `HTTP OAuth for ${a.label}` })
}

describe("a Grok account the router can't connect straight to xAI", () => {
  test.each([
    [GROK_QA.oldCli, "Grok CLI too old", "xAI refuses this version of the Grok CLI. Update it on the router's computer."],
    [GROK_QA.badFile, "Bad sign-in file", "The router can't use this account's sign-in file. Turn HTTP OAuth off, or remove the account and add it again."],
  ])("%s says so on its row, and what to do in its drawer", async (id, short, full) => {
    const a = await account(id)
    const now = Date.now()
    // A snapshot from before it, as just after the switch: the account's own word counts.
    const before = deriveAccountCapacity({ ...a, direct_problem: null }, now)
    const { container, unmount } = render(<AccountRow cap={before} account={a} now={now} onOpen={() => {}} />)
    expect(container.querySelector(".a-tags .tag-crit")).toHaveTextContent(short)
    expect(container.querySelector(".st")).toHaveTextContent(/^⊘Excluded$/)
    unmount()
    await openDrawer(a)
    expect(screen.getByText("Last error", { selector: "dt" }).nextElementSibling).toHaveTextContent(full)
  })

  test("the tag comes from the router's code, never from its words", async () => {
    const a = await account(GROK_QA.oldCli)
    expect(directProblem({ ...a, last_error: "other words" })?.short).toBe("Grok CLI too old")
    expect(directProblem({ ...a, direct_problem: null })).toBeNull()
    expect(directProblem({ ...a, direct_problem: undefined })).toBeNull()
    expect(directProblem(await account(GROK_QA.on))).toBeNull()
  })

  /** Both rows read Excluded with their tag, and the one Next is on `nextId`: the working account whose week ends first. */
  async function expectLeftOut(nextId: string = GROK_QA.off) {
    const grok = await screen.findByRole("region", { name: "Grok" })
    expect(grok.querySelector(".phead-t .mu")).toHaveTextContent("3 ready · 2 excluded")
    await showList("Grok")
    for (const [id, tag] of [[GROK_QA.oldCli, "Grok CLI too old"], [GROK_QA.badFile, "Bad sign-in file"]]) {
      const row = grok.querySelector<HTMLElement>(`.arow2[data-account="${id}"]`)!
      expect(row.querySelector(".st")).toHaveTextContent(/^⊘Excluded$/)
      expect(row.querySelector(".tag-crit")).toHaveTextContent(tag!)
    }
    const next = [...grok.querySelectorAll(".a-next")].map((x) => x.closest<HTMLElement>(".arow2")!.dataset.account)
    expect(next).toEqual([nextId])
  }

  test("Accounts counts it as excluded, and never as next", async () => {
    render(<Accounts />)
    await expectLeftOut()
  })

  test.each([
    ["the one behind it is next", [[GROK_QA.oldCli, GROK_QA.badFile, GROK_QA.on], [GROK_QA.unsaved]], GROK_QA.on],
    ["with none behind it, the best placed one is, not another model's", [[GROK_QA.oldCli, GROK_QA.badFile], [GROK_QA.on]], GROK_QA.off],
  ])("Overview does too, also while the router would still try it first: %s", async (_, models, nextId) => {
    onTestFinished(() => void (tried.models = []))
    tried.models = models
    render(<Overview />)
    await expectLeftOut(nextId)
  })

  test("a lock it still holds is no alert", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const capacity = { ...ov.capacity!, accounts: ov.capacity!.accounts.map((c) => (c.account_id === GROK_QA.oldCli ? { ...c, excluded: false, binding: "lock", state: "locked" as const } : c)) }
    const locked = (snapshot: PoolCapacitySnapshot) => overviewAlerts(ov, snapshot, [], 20).shown.find((a) => a.key === "locked")?.text
    expect(locked(capacity)).toBe(locked(ov.capacity!))
  })

  test("its row is back as soon as the account says so, before the next overview", async () => {
    const now = Date.now()
    const { capacity } = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const bad = await account(GROK_QA.oldCli)
    const row = (over: Partial<Account>) => capacityFor([{ ...bad, ...over }], capacity, now).get(bad.id)!
    expect(isExcluded(row({}))).toBe(true)
    const back = row({ direct_problem: null })
    expect(isExcluded(back)).toBe(false)
    expect(back).toMatchObject({ state: "ready", usable_now_pct: 55 })
    // Account health still excludes it, or an older router that doesn't say: the overview's word stands.
    expect(isExcluded(row({ direct_problem: null, account_health: { excluded: true } as AccountHealth }))).toBe(true)
    expect(isExcluded(row({ direct_problem: undefined }))).toBe(true)
  })
})

describe("the question before a Grok account connects straight to xAI", () => {
  test("opens on Cancel, so a second press of the key turns nothing on", async () => {
    const user = userEvent.setup()
    const control = await openDrawer(await account(GROK_QA.off))
    control.focus()
    await user.keyboard(" ")
    const ask = await screen.findByRole("alertdialog", { name: "Connect Grok #1 straight to xAI?" })
    await waitFor(() => expect(within(ask).getByRole("button", { name: "Cancel" })).toHaveFocus())
    await user.keyboard(" ")
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull())
    expect((await account(GROK_QA.off)).http_oauth_enabled).toBe(false)
  })

  test("a save that fails is shown in it, and the switch stays off", async () => {
    const user = userEvent.setup()
    const a = await account(GROK_QA.unsaved)
    const control = await openDrawer(a)
    await user.click(control)
    const ask = await screen.findByRole("alertdialog", { name: `Connect ${a.label} straight to xAI?` })
    await user.click(within(ask).getByRole("button", { name: "Connect" }))
    expect(await within(ask).findByRole("alert")).toHaveTextContent("Can't reach the router")
    expect(control).not.toBeChecked()
  })

  test("the portal's other questions open as before, on their first button", async () => {
    const user = userEvent.setup()
    await openDrawer(await account(GROK_QA.off))
    screen.getByRole("button", { name: "Remove Grok #1" }).focus()
    await user.keyboard("{Enter}")
    const ask = await screen.findByRole("alertdialog", { name: "Remove Grok #1?" })
    await waitFor(() => expect(within(ask).getByRole("button", { name: "Remove" })).toHaveFocus())
  })
})
