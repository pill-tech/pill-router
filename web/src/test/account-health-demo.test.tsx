import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterAll, describe, expect, onTestFinished, test, vi } from "vitest"
import { DEMO_VALUES, isDemo } from "../api/client"
import { HEALTH_QA, PROBE_CALLS, SLOW_PROBE, demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"
import type { Account, OverviewResponse, ProbeResult, RouteTestReport } from "../api/types"
import { AccountDrawer } from "../components/AccountDrawer"
import { AccountRow } from "../components/Capacity"
import { deriveAccountCapacity } from "../lib/capacity"

// Hoisted above the imports: the demo and the client load under `?demo=health`, so the page talks to the demo
// directly, as in the browser.
vi.hoisted(() => window.history.replaceState(null, "", "/?demo=health"))

afterAll(() => window.history.replaceState(null, "", "/"))

const probePath = (id: string) => `/api/accounts/${id}/probe`

async function account(id: string): Promise<Account> {
  const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
  return accounts.find((a) => a.id === id)!
}

function openDrawer(a: Account) {
  const now = Date.now()
  render(<AccountDrawer account={a} cap={deriveAccountCapacity(a, now)} now={now} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
  return screen.findByRole("region", { name: "Health" })
}

const kv = (sec: HTMLElement, label: string) => within(sec).getByText(label, { selector: "dt" }).nextElementSibling as HTMLElement

describe("the ?demo=health QA scenario", () => {
  test("is a demo scenario of its own", () => {
    expect(DEMO_VALUES).toEqual(["1", "workspace", "health", "estimates", "grok"])
    expect(isDemo).toBe(true)
  })

  test("the suspect account shows its chip, keeps its bars and is ranked last, still routable", async () => {
    const a = await account(HEALTH_QA.suspect)
    expect(a.account_health).toMatchObject({ state: "suspect", reason: "PROBE_FAILED", excluded: false, auto_probe: true })
    expect(a.account_health!.last_probe).toMatchObject({ ok: false, error_class: "unknown", error: "probe timed out after 90s" })
    expect(a.account_health!.next_probe_at).not.toBeNull()
    const now = Date.now()
    const { container } = render(<AccountRow cap={deriveAccountCapacity(a, now)} account={a} now={now} onOpen={() => {}} />)
    expect(container.querySelector(".a-health")).toHaveTextContent(/^Suspect · Test turn failed$/)
    expect(container.querySelector(".st")).toHaveTextContent(/^●Ready$/)
    expect(container.querySelectorAll(".cap-s").length).toBeGreaterThan(0)
    const r = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "gemini-4-neon" })
    const accts = r.chain.filter((k) => k.startsWith("acct:"))
    expect(accts[accts.length - 1]).toBe(`acct:${HEALTH_QA.suspect}`)
    expect(r.skipped.some(([k]) => k === `acct:${HEALTH_QA.suspect}`)).toBe(false)
  })

  test("the slow test turn stays pending, a second click sends nothing, and it ends healthy", async () => {
    SLOW_PROBE.ms = 900
    // If this test stops halfway, its test turn still runs, and the next test's would answer 409. Wait for it to end.
    onTestFinished(async () => {
      while ((await account(HEALTH_QA.slow)).account_health?.probing);
    })
    const a = await account(HEALTH_QA.slow)
    expect(a.account_health).toMatchObject({ state: "unverified", probing: false })
    const sec = await openDrawer(a)
    const btn = within(sec).getByRole("button", { name: `Run test turn on ${a.label}` })
    // Two clicks before the button can re-render: the second never sends a second test turn (it would answer 409).
    act(() => {
      btn.click()
      btn.click()
    })
    expect(btn).toBeDisabled()
    expect(btn).toHaveTextContent(/^Testing$/)
    // A refresh mid-run reads the account as probing.
    await waitFor(async () => expect((await account(HEALTH_QA.slow)).account_health?.probing).toBe(true))
    expect(btn).toBeDisabled()
    await waitFor(() => expect(kv(sec, "Last test turn")).toHaveTextContent(/^Passed · /))
    expect(kv(sec, "State")).toHaveTextContent(/^Healthy$/)
    expect(within(sec).queryByRole("alert")).toBeNull()
    await waitFor(() => expect(within(sec).getByRole("button", { name: `Run test turn on ${a.label}` })).toBeEnabled())
    expect((await account(HEALTH_QA.slow)).account_health).toMatchObject({ state: "healthy", probing: false })
    // The demo's request counter: two clicks, one request.
    expect(PROBE_CALLS[HEALTH_QA.slow]).toBe(1)
    expect((globalThis as { __pillDemoProbeCalls?: Record<string, number> }).__pillDemoProbeCalls?.[HEALTH_QA.slow]).toBe(1)
  })

  test("while the slow test turn runs, the account reads as probing and a second one answers 409", async () => {
    SLOW_PROBE.ms = 1500
    // On a fake clock, so the requests below always land inside the 1.5 s, however slow the machine.
    vi.useFakeTimers({ toFake: ["setTimeout"] })
    onTestFinished(() => void vi.useRealTimers())
    /** Let one demo request (140 ms) answer. */
    const answered = async <T,>(request: Promise<T>) => (await Promise.all([request, vi.advanceTimersByTimeAsync(140)]))[0]
    const first = demoFetch<ProbeResult>("POST", probePath(HEALTH_QA.slow), {})
    const mid = await answered(account(HEALTH_QA.slow))
    expect(mid.account_health?.probing).toBe(true)
    const ov = await answered(demoFetch<OverviewResponse>("GET", "/api/overview"))
    expect(ov.accounts.find((x) => x.id === HEALTH_QA.slow)!.account_health?.probing).toBe(true)
    await expect(answered(demoFetch("POST", probePath(HEALTH_QA.slow), {}))).rejects.toMatchObject({ status: 409, message: "A test turn on this account is already running" })
    await vi.advanceTimersByTimeAsync(SLOW_PROBE.ms)
    const done = await first
    expect(done).toMatchObject({ ok: true })
    expect(done.account_health).toMatchObject({ state: "healthy", probing: false })
    expect((await answered(account(HEALTH_QA.slow))).account_health?.probing).toBe(false)
  })

  test("a test turn that never reaches the router shows the drawer's plain error", async () => {
    await expect(demoFetch("POST", probePath(HEALTH_QA.unreachable), {})).rejects.toMatchObject({ status: 0, kind: "network", message: "Can't reach the router" })
    await expect(demoFetch("POST", probePath(HEALTH_QA.unreachable), {})).rejects.toBeInstanceOf(ApiError)
    const a = await account(HEALTH_QA.unreachable)
    const sec = await openDrawer(a)
    await userEvent.setup().click(within(sec).getByRole("button", { name: `Run test turn on ${a.label}` }))
    const alert = await within(sec).findByRole("alert")
    expect(alert).toHaveTextContent(/^Can't reach the router$/)
    expect(alert).toHaveClass("inline-err")
    await waitFor(() => expect(within(sec).getByRole("button", { name: `Run test turn on ${a.label}` })).toBeEnabled())
  })

  test("the default demo's health states are all still there", async () => {
    const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    const h = (id: string) => accounts.find((a) => a.id === id)!.account_health
    expect(h("ag-ultra-8")).toMatchObject({ state: "broken", reason: "NEVER_SERVED", excluded: true })
    expect(h("ag-ultra-10")).toMatchObject({ state: "broken", reason: "TENANT_DRAIN", domain: "tenant-a.example", excluded: true })
    expect(h("ag-ultra-11")).toMatchObject({ state: "broken", reason: "TENANT_DRAIN", domain: "tenant-a.example", excluded: true })
    expect(h("muse-1")).toMatchObject({ state: "unverified" })
    for (const a of accounts) expect(a.account_health?.probe_supported).toBe(true)
  })
})
