import { act, render, screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { App } from "../App"
import { demoFetch } from "../api/demo"
import type { Account, AccountHealth, ActivityEventsPage, Attention, OverviewResponse, ProbeResult, QuotaBucket, RoutePreview, RouteTestReport } from "../api/types"
import { AccountDrawer, healthRouting, probeLine } from "../components/AccountDrawer"
import { ActivityLog, KIND_FILTERS, eventTone } from "../components/ActivityLog"
import { AccountRow } from "../components/Capacity"
import { deriveAccountCapacity } from "../lib/capacity"
import { healthLabel, skipReason, when } from "../lib/format"
import { Accounts } from "../views/Accounts"
import { Overview, overviewAlerts } from "../views/Overview"
import { Routes } from "../views/Routes"
import { openWallGroups, reply, stubFetchWithDemo, type Call } from "./fetch-demo"

const NOW = Date.now()
const inH = (h: number) => new Date(NOW + h * 3_600_000).toISOString()
const bucket = (key: string, used: number, h: number): QuotaBucket => ({ key, used_pct: used, resets_at: inH(h), eligible: true, ineligible_reason: null })

function acct(id: string, label: string, over: Partial<Account> = {}): Account {
  return {
    id,
    provider: "claude_code",
    label,
    plan_tier: "pro",
    enabled: true,
    http_oauth_enabled: false,
    http_oauth_supported: true,
    status: "active",
    needs_signin: false,
    validation_required: false,
    expiring_soon: false,
    last_error: null,
    last_checked_at: inH(-0.05),
    credential_expires_at: null,
    buckets: [bucket("five_hour", 10, 2), bucket("seven_day", 30, 90)],
    lock: null,
    active_sessions: 0,
    grants: [],
    ...over,
  }
}

function health(over: Partial<AccountHealth> = {}): AccountHealth {
  return {
    state: "healthy",
    reason: null,
    since: inH(-30),
    enforced: true,
    excluded: false,
    domain: null,
    evidence: { failed: 0, succeeded: 20, window_attempts: 20, window_succeeded: 20 },
    last_success_at: inH(-1),
    last_probe: null,
    next_probe_at: null,
    probe_supported: true,
    auto_probe: true,
    probing: false,
    ...over,
  }
}

/** A seat that has never served: its last test turn ran out of quota. */
const NEVER_SERVED = health({
  state: "broken",
  reason: "NEVER_SERVED",
  excluded: true,
  domain: "tenant-a.example",
  evidence: { failed: 12, succeeded: 0, window_attempts: 12, window_succeeded: 0 },
  last_success_at: null,
  last_probe: { at: inH(-2), ok: false, error_class: "quota", error: "Resource has been exhausted (check quota)", latency_ms: 840, model: "gemini-4-neon", trigger: "auto" },
  next_probe_at: inH(3),
})

let calls: Call[]
beforeEach(() => {
  calls = stubFetchWithDemo()
  window.history.replaceState(null, "", "/")
})
afterEach(() => {
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

// ------------------------------------------------------------------ rows

describe("account rows", () => {
  const row = (h: AccountHealth | null | undefined, isNext = false) => {
    const a = acct("w-1", "Work", h === undefined ? {} : { account_health: h })
    return render(<AccountRow cap={deriveAccountCapacity(a, NOW)} account={a} now={NOW} isNext={isNext} onOpen={() => {}} />).container
  }

  test("a broken account takes the critical chip with its reason, and never carries Next", () => {
    const c = row(NEVER_SERVED, true)
    const chip = c.querySelector(".a-health")!
    expect(chip).toHaveTextContent(/^Broken · Never served$/)
    expect(chip).toHaveClass("tag", "tag-crit")
    expect(c.querySelector(".a-next")).toBeNull()
    expect(c).not.toHaveTextContent("NEVER_SERVED")
  })

  test("suspect reads as a warning and unverified stays quiet", () => {
    const suspect = row(health({ state: "suspect", reason: "PROBE_FAILED" }), true).querySelector(".a-health")!
    expect(suspect).toHaveTextContent(/^Suspect · Test turn failed$/)
    expect(suspect).toHaveClass("tag", "tag-line")
    expect(suspect).not.toHaveClass("tag-crit")
    // Only an excluded account loses Next.
    expect(document.querySelector(".a-next")).not.toBeNull()

    const unverified = row(health({ state: "unverified" })).querySelector(".a-health")!
    expect(unverified).toHaveTextContent(/^Unverified$/)
    expect(unverified).toHaveClass("tag", "tag-mu")
    expect(unverified).not.toHaveClass("tag-crit")
  })

  test("a healthy account, or a router without health, shows nothing extra", () => {
    expect(row(health()).querySelector(".a-health")).toBeNull()
    expect(row(null).querySelector(".a-health")).toBeNull()
    expect(row(undefined).querySelector(".a-health")).toBeNull()
    expect(healthLabel(health())).toBeNull()
    expect(healthLabel(health({ state: "broken", reason: "TENANT_DRAIN" }))).toBe("Broken · Whole domain out")
  })
})

// ------------------------------------------------------------------ drawer

function openDrawer(h: AccountHealth | null) {
  const a = acct("w-1", "Work", { account_health: h })
  render(<AccountDrawer account={a} cap={deriveAccountCapacity(a, NOW)} now={NOW} onClose={() => {}} onSignin={() => {}} onRename={() => {}} />)
  return screen.findByRole("region", { name: "Health" })
}

const kv = (sec: HTMLElement, label: string) => within(sec).getByText(label, { selector: "dt" }).nextElementSibling as HTMLElement

describe("the drawer's Health section", () => {
  test("labelled rows: state, reason, since, last served, attempts, domain, routing and test turns", async () => {
    const sec = await openDrawer(NEVER_SERVED)
    expect(kv(sec, "State")).toHaveTextContent(/^Broken$/)
    expect(kv(sec, "State").querySelector(".tag-crit")).not.toBeNull()
    expect(kv(sec, "Reason")).toHaveTextContent(/^Never served$/)
    expect(kv(sec, "Since")).toHaveTextContent(when(NEVER_SERVED.since, NOW))
    expect(kv(sec, "Last served")).toHaveTextContent(/^Never$/)
    expect(kv(sec, "Attempts")).toHaveTextContent(/^12 failed · 0 served$/)
    expect(kv(sec, "Domain")).toHaveTextContent(/^tenant-a\.example$/)
    expect(kv(sec, "Routing")).toHaveTextContent(/^Excluded$/)
    expect(kv(sec, "Last test turn")).toHaveTextContent(/^Failed · Out of quota · Resource has been exhausted \(check quota\) · gemini-4-neon · 2h ago$/)
    expect(kv(sec, "Next test")).toHaveTextContent(/^in 3h$/)
    expect(sec).not.toHaveTextContent(/NEVER_SERVED|error_class/)
    await act(async () => {})
  })

  test("routing reads Flag only when health is not enforced, Ranked last for suspect or unverified when it is", async () => {
    const sec = await openDrawer(health({ state: "suspect", reason: "PROBE_FAILED", enforced: false }))
    expect(kv(sec, "Routing")).toHaveTextContent(/^Flag only$/)
    expect(healthRouting({ state: "suspect", enforced: true, excluded: false })).toBe("Ranked last")
    expect(healthRouting({ state: "unverified", enforced: true, excluded: false })).toBe("Ranked last")
    expect(healthRouting({ state: "broken", enforced: false, excluded: false })).toBe("Flag only")
    expect(healthRouting({ state: "broken", enforced: true, excluded: true })).toBe("Excluded")
    expect(healthRouting({ state: "healthy", enforced: true, excluded: false })).toBeNull()
    expect(probeLine({ ok: true, error_class: null, error: null, latency_ms: 1200 })).toBe("Passed · 1.2 s")
    // A raw body is never shown: only the plain class.
    expect(probeLine({ ok: false, error_class: "permission", error: '{"error":{"code":403}}', latency_ms: 90 })).toBe("Failed · No permission")
    await act(async () => {})
  })

  test("a healthy account has no Routing row", async () => {
    const sec = await openDrawer(health())
    expect(kv(sec, "State")).toHaveTextContent(/^Healthy$/)
    expect(within(sec).queryByText("Routing", { selector: "dt" })).toBeNull()
    expect(within(sec).queryByText("Reason", { selector: "dt" })).toBeNull()
    await act(async () => {})
  })

  test("Run test turn posts to the probe endpoint and shows the result in place", async () => {
    const result: ProbeResult = {
      ok: true,
      error_class: null,
      error: null,
      latency_ms: 1200,
      model: "gemini-4-neon",
      at: new Date(NOW + 1000).toISOString(),
      account_health: health({ last_probe: { at: new Date(NOW + 1000).toISOString(), ok: true, error_class: null, error: null, latency_ms: 1200, model: "gemini-4-neon", trigger: "manual" } }),
    }
    calls = stubFetchWithDemo({ "POST /api/accounts/w-1/probe": result })
    const user = userEvent.setup()
    const sec = await openDrawer(NEVER_SERVED)
    await user.click(within(sec).getByRole("button", { name: "Run test turn on Work" }))
    await waitFor(() => expect(kv(sec, "Last test turn")).toHaveTextContent(/^Passed · 1\.2 s · gemini-4-neon · just now$/))
    const call = calls.find((c) => c.method === "POST" && c.url === "/api/accounts/w-1/probe")!
    expect(call).toBeDefined()
    expect(call.body).toEqual({})
    expect(call.headers["X-Pill-Router-CSRF"]).toBe("1")
    // The reply's own reading stands until the account refreshes.
    expect(kv(sec, "State")).toHaveTextContent(/^Healthy$/)
    expect(within(sec).queryByText("Routing", { selector: "dt" })).toBeNull()
    expect(within(sec).getByRole("button", { name: "Run test turn on Work" })).toBeEnabled()
  })

  test("a provider without a test turn offers no button", async () => {
    await openDrawer(health({ probe_supported: false }))
    expect(screen.queryByRole("button", { name: /Run test turn/ })).toBeNull()
    await act(async () => {})
  })

  test("a 501 from the router reads in plain words", async () => {
    calls = stubFetchWithDemo({ "POST /api/accounts/w-1/probe": reply(501, { error: { type: "not_implemented", message: "probe not supported" } }) })
    const user = userEvent.setup()
    const sec = await openDrawer(NEVER_SERVED)
    await user.click(within(sec).getByRole("button", { name: "Run test turn on Work" }))
    expect(await within(sec).findByRole("alert")).toHaveTextContent("This provider has no test turn")
  })

  test("a 409 from the router shows the router's own words inline", async () => {
    const message = "a test turn on this account is already running"
    calls = stubFetchWithDemo({ "POST /api/accounts/w-1/probe": reply(409, { error: { type: "conflict", message } }) })
    const user = userEvent.setup()
    const sec = await openDrawer(NEVER_SERVED)
    await user.click(within(sec).getByRole("button", { name: "Run test turn on Work" }))
    const alert = await within(sec).findByRole("alert")
    expect(alert).toHaveTextContent(message)
    expect(alert).toHaveClass("inline-err")
    await waitFor(() => expect(within(sec).getByRole("button", { name: "Run test turn on Work" })).toBeEnabled())
  })

  test("no Next test row when the router does not test the account on its own", async () => {
    const sec = await openDrawer(health({ auto_probe: false, next_probe_at: null }))
    expect(within(sec).queryByText("Next test", { selector: "dt" })).toBeNull()
    // The button still runs a test turn on demand.
    expect(within(sec).getByRole("button", { name: "Run test turn on Work" })).toBeEnabled()
    await act(async () => {})
  })

  test("while a test turn is running the button stays pending", async () => {
    const sec = await openDrawer(health({ probing: true }))
    const btn = within(sec).getByRole("button", { name: "Run test turn on Work" })
    expect(btn).toBeDisabled()
    expect(btn).toHaveTextContent(/^Testing$/)
    await act(async () => {})
  })
})

// ------------------------------------------------------------------ drained domain

describe("a drained Workspace domain", () => {
  test("Accounts shows one domain notice and no alert per seat; the rows keep their chip", async () => {
    render(<Accounts />)
    const notes = await screen.findAllByRole("note", { name: "Whole domain out: tenant-a.example" })
    expect(notes).toHaveLength(1)
    expect(notes[0]).toHaveTextContent(/^Whole domain outtenant-a\.example · AI Ultra · 2 accounts · since /)
    expect(screen.queryAllByRole("alert").filter((el) => /Ultra #1[01]/.test(el.textContent ?? ""))).toEqual([])
    await openWallGroups()
    expect(screen.getAllByText("Broken · Whole domain out").length).toBeGreaterThanOrEqual(2)
    expect(document.body).not.toHaveTextContent("TENANT_DRAIN")
    await act(async () => {})
  })

  test("the demo names the domain once in the summary and in the alerts", async () => {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    const drains = ov.summary.attention.filter((a) => a.kind === "domain_health")
    expect(drains).toHaveLength(1)
    expect(drains[0]).toMatchObject({ domain: "tenant-a.example", accounts: 2, reason: "TENANT_DRAIN" })
    expect(ov.summary.account_health?.drained_domains).toMatchObject([{ domain: "tenant-a.example", accounts: ["ag-ultra-10", "ag-ultra-11"] }])
    // No seat of the domain gets an alert of its own.
    expect(ov.summary.attention.some((a) => a.kind === "account_health" && (a.account_id === "ag-ultra-10" || a.account_id === "ag-ultra-11"))).toBe(false)
    const all = overviewAlerts(ov, ov.capacity!, [], 20).shown
    expect(all.filter((a) => a.text === "Whole domain out").map((a) => a.detail)).toEqual(["tenant-a.example · AI Ultra · 2 accounts"])
    expect(all.some((a) => /Ultra #1[01]/.test(a.text))).toBe(false)
  })
})

// ------------------------------------------------------------------ overview and nav counts

describe("attention counts", () => {
  async function demoOverview(attention: Attention[], count: number): Promise<OverviewResponse> {
    const ov = await demoFetch<OverviewResponse>("GET", "/api/overview")
    return { ...ov, summary: { ...ov.summary, attention, account_health: { ...ov.summary.account_health!, attention: count, drained_domains: [] } } }
  }
  const item = (account_id: string, state: "suspect" | "broken"): Attention => ({
    kind: "account_health",
    account_id,
    provider: "antigravity",
    state,
    reason: state === "broken" ? "NEVER_SERVED" : "PROBE_FAILED",
    since: inH(-3),
  })

  test("one unhealthy account is named with its reason; several are counted", async () => {
    const one = await demoOverview([item("ag-ultra-8", "broken")], 1)
    expect(overviewAlerts(one, one.capacity!, []).shown[0]).toMatchObject({ text: "Antigravity Ultra #8 is broken", detail: "Never served" })
    const many = await demoOverview([item("ag-ultra-8", "broken"), item("ag-ultra-3", "suspect")], 2)
    expect(overviewAlerts(many, many.capacity!, []).shown[0]).toMatchObject({ text: "2 accounts are unhealthy", detail: "1 broken · 1 suspect" })
    // Alerts come from the items only: a bare count names nothing.
    const bare = await demoOverview([], 3)
    expect(overviewAlerts(bare, bare.capacity!, [], 20).shown.some((a) => a.key === "health" || a.text.includes("unhealthy"))).toBe(false)
  })

  test("a domain_health item is one domain alert with the account count", async () => {
    const domain: Attention = {
      kind: "domain_health",
      domain: "tenant-b.example",
      provider: "antigravity",
      plan_tier: "g1-ultra-tier, g1-pro-tier",
      accounts: 3,
      reason: "TENANT_DRAIN",
      since: inH(-2),
    }
    // A seat that names the domain gets no alert of its own.
    const seat: Attention = { ...(item("ag-ultra-3", "broken") as Extract<Attention, { kind: "account_health" }>), reason: "TENANT_DRAIN", domain: "Tenant-B.example" }
    const ov = await demoOverview([domain, seat], 3)
    const all = overviewAlerts(ov, ov.capacity!, [], 20).shown
    const drains = all.filter((a) => a.text === "Whole domain out")
    expect(drains).toHaveLength(1)
    expect(drains[0]!.detail).toBe("tenant-b.example · AI Ultra, AI Pro · 3 accounts")
    expect(all.some((a) => a.key === "health")).toBe(false)
    // The summary list and the alert for the same domain, in another case, are still one domain.
    const both = await demoOverview([domain], 3)
    both.summary.account_health = {
      ...both.summary.account_health!,
      drained_domains: [{ domain: "TENANT-B.EXAMPLE", plan_tier: "g1-ultra-tier", accounts: ["ag-ultra-3", "ag-ultra-4", "ag-ultra-5"], since: inH(-2) }],
    }
    expect(overviewAlerts(both, both.capacity!, [], 20).shown.filter((a) => a.text === "Whole domain out")).toHaveLength(1)
  })

  test("an account that only needs a sign-in gets that one alert, never a second health alert", async () => {
    const signin: Attention = { kind: "needs_signin", account_id: "ag-ultra-3", provider: "antigravity" }
    // The router counts it out of the health attention, and an older router's health item for it is ignored.
    const ov = await demoOverview([signin], 0)
    const alerts = overviewAlerts(ov, ov.capacity!, [], 20).shown
    expect(alerts.filter((a) => a.key === "signin").map((a) => a.text)).toEqual(["Antigravity Ultra #3 needs sign-in"])
    expect(alerts.some((a) => a.key === "health")).toBe(false)
    const older = await demoOverview([signin, { ...(item("ag-ultra-3", "broken") as Extract<Attention, { kind: "account_health" }>), reason: "SIGNIN" }], 1)
    const again = overviewAlerts(older, older.capacity!, [], 20).shown
    expect(again.filter((a) => a.text.includes("Antigravity Ultra #3"))).toHaveLength(1)
    expect(again.some((a) => a.key === "health")).toBe(false)
  })

  test("the Overview shows the domain alert in plain words", async () => {
    render(<Overview />)
    const alert = await waitFor(() => {
      const a = screen.getAllByRole("alert").find((el) => el.textContent?.includes("Whole domain out"))
      expect(a).toBeDefined()
      return a!
    })
    expect(alert).toHaveTextContent("tenant-a.example · AI Ultra · 2 accounts")
    expect(within(alert).getByRole("link", { name: "Open accounts" })).toHaveAttribute("href", "/accounts")
    expect(document.body).not.toHaveTextContent(/TENANT_DRAIN|NEVER_SERVED/)
    await act(async () => {})
  })

  test("the Accounts nav badge counts each enabled account needing action once, unhealthy ones included", async () => {
    const accounts = [
      acct("a", "Signin and broken", { needs_signin: true, account_health: health({ state: "broken", reason: "SIGNIN" }) }),
      acct("b", "Suspect", { account_health: health({ state: "suspect", reason: "PROBE_FAILED" }) }),
      acct("c", "Unverified", { account_health: health({ state: "unverified" }) }),
      acct("d", "Off and broken", { enabled: false, account_health: health({ state: "broken", reason: "NEVER_SERVED" }) }),
      acct("e", "Fine", { account_health: health() }),
      acct("f", "Older router"),
    ]
    stubFetchWithDemo({ "GET /api/accounts": { accounts } })
    render(<App />)
    const nav = await screen.findByRole("navigation", { name: "Main" })
    expect(await within(nav).findByLabelText("2 accounts need attention")).toHaveTextContent(/^2$/)
  })
})

// ------------------------------------------------------------------ route skip reason

describe("a broken account skipped by routing", () => {
  test("BROKEN codes read in plain words", () => {
    expect(skipReason("BROKEN:NEVER_SERVED")).toBe("Broken · Never served")
    expect(skipReason("BROKEN:TENANT_DRAIN")).toBe("Broken · Whole domain out")
    expect(skipReason("BROKEN")).toBe("Broken")
    expect(skipReason("RESTING")).toBe("Resting")
  })

  test("the demo router skips an excluded account with its reason", async () => {
    const pv = await demoFetch<RoutePreview>("GET", "/api/route/preview?model=gemini-4-neon")
    expect(pv.skipped.find((s) => s.id === "ag-ultra-8")).toMatchObject({ reason: "BROKEN:NEVER_SERVED", plain_reason: "Broken · Never served" })
    expect([pv.next, ...pv.alternates].some((t) => t?.kind === "subscription" && t.account_id === "ag-ultra-8")).toBe(false)
  })

  test("the route test shows the skip in plain words", async () => {
    const report: RouteTestReport = {
      model: "gemini-4-neon",
      session: null,
      ok: true,
      error: null,
      affinity: { decision: "none" },
      chain: ["acct:ag-ultra-1"],
      selected: "acct:ag-ultra-1",
      plan: null,
      api_tiers: [],
      skipped: [["acct:ag-ultra-8", "BROKEN:NEVER_SERVED"]],
    }
    stubFetchWithDemo({ "POST /api/route/test": report })
    window.history.replaceState(null, "", "/routes?model=gemini-4-neon")
    const user = userEvent.setup()
    render(<Routes />)
    await user.click(await screen.findByRole("button", { name: "Test route" }, { timeout: 5000 }))
    const skipped = await screen.findByText("· Broken · Never served")
    expect(skipped.parentElement?.textContent).toContain("Antigravity Ultra #8")
    expect(document.body).not.toHaveTextContent("BROKEN:")
  })
})

// ------------------------------------------------------------------ activity

describe("account health in the activity log", () => {
  const page: ActivityEventsPage = {
    events: [
      { id: 3, ts: inH(-0.1), kind: "account_health", severity: "warn", provider: "antigravity", account_id: "w-1", summary: "Work: broken (Never served)", detail: { state: "broken", reason: "NEVER_SERVED", previous_state: "unverified", previous_reason: null } },
      { id: 2, ts: inH(-1), kind: "account_health", severity: "info", provider: "antigravity", account_id: "w-2", summary: "Home: healthy again", detail: { state: "healthy", reason: null, previous_state: "suspect", previous_reason: "PROBE_FAILED" } },
      { id: 1, ts: inH(-2), kind: "account_health", severity: "info", provider: "antigravity", account_id: "w-3", summary: "Spare: suspect (Test turn failed)", detail: { state: "suspect", reason: "PROBE_FAILED", previous_state: "healthy", previous_reason: null, domain: "tenant-b.example" } },
    ],
    has_more: false,
    next_before_id: null,
  }

  test("broken takes the critical tone, suspect a warning, healthy plain information", () => {
    expect(eventTone(page.events[0]!)).toBe("crit")
    expect(eventTone(page.events[1]!)).toBe("info")
    expect(eventTone(page.events[2]!)).toBe("warn")
    // No readable detail: the router's severity decides.
    expect(eventTone({ kind: "account_health", severity: "error" })).toBe("crit")
    expect(KIND_FILTERS).toContainEqual({ value: "account_health", label: "Health" })
  })

  test("rows show the router's summary only, with a Signal dot for broken", async () => {
    stubFetchWithDemo({ "GET /api/events": page })
    render(<ActivityLog now={NOW} limit={15} filters label="Recent activity" />)
    const list = await screen.findByRole("list", { name: "Recent activity" })
    const items = within(list).getAllByRole("listitem")
    expect(items).toHaveLength(3)
    expect(items[0]).toHaveTextContent("Work: broken (Never served)")
    expect(items[0]!.querySelector(".dot-sig")).not.toBeNull()
    expect(items[1]!.querySelector(".dot-sig")).toBeNull()
    expect(items[2]!.querySelector(".dot-sig")).toBeNull()
    expect(list).not.toHaveTextContent(/NEVER_SERVED|previous_state|tenant-b/)
  })

  test("the Health filter asks the router for health events only", async () => {
    const user = userEvent.setup()
    render(<ActivityLog now={NOW} limit={15} filters label="Recent activity" />)
    const filters = await screen.findByRole("group", { name: "Recent activity: show" })
    await user.click(within(filters).getByRole("button", { name: "Health" }))
    await waitFor(() => expect(calls.some((c) => c.url === "/api/events?limit=15&kind=account_health")).toBe(true))
    const list = await screen.findByRole("list", { name: "Recent activity" })
    await waitFor(() => {
      const items = within(list).getAllByRole("listitem")
      expect(items.length).toBeGreaterThan(0)
      for (const li of items) expect(li).toHaveTextContent(/broken|healthy/)
    })
  })
})

// ------------------------------------------------------------------ demo test turns (last: they change the demo's state)

describe("the demo's test turn", () => {
  test("a pass makes the account healthy, never unverified", async () => {
    const muse = await demoFetch<ProbeResult>("POST", "/api/accounts/muse-1/probe", {})
    expect(muse).toMatchObject({ ok: true, error_class: null })
    expect(muse.account_health).toMatchObject({ state: "healthy", reason: null, last_success_at: muse.at, next_probe_at: null, probe_supported: true, probing: false })
    expect(muse.account_health.last_probe?.at).toBe(muse.at)
    const ok = await demoFetch<ProbeResult>("POST", "/api/accounts/cc-max-1/probe", {})
    expect(ok.account_health).toMatchObject({ state: "healthy", reason: null, last_success_at: ok.at, auto_probe: false })
  })

  test("a failed test turn on an account that never served makes it broken; on one that served it only records the turn", async () => {
    const quota = await demoFetch<ProbeResult>("POST", "/api/accounts/ag-ultra-8/probe", {})
    expect(quota).toMatchObject({ ok: false, error_class: "quota" })
    expect(quota.account_health).toMatchObject({ state: "broken", reason: "PROBE_FAILED", auto_probe: true })
    const before = (await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")).accounts.find((a) => a.id === "ag-ultra-10")!.account_health!
    const drained = await demoFetch<ProbeResult>("POST", "/api/accounts/ag-ultra-10/probe", {})
    expect(drained.ok).toBe(false)
    expect(drained.account_health).toMatchObject({ state: before.state, reason: before.reason, since: before.since, last_success_at: before.last_success_at })
    expect(drained.account_health.last_probe?.at).toBe(drained.at)
    await expect(demoFetch("POST", "/api/accounts/nope/probe", {})).rejects.toMatchObject({ status: 404 })
  })

  test("every demo account has a test turn; only Antigravity accounts are tested on their own", async () => {
    const { accounts } = await demoFetch<{ accounts: Account[] }>("GET", "/api/accounts")
    for (const a of accounts) {
      expect(a.account_health?.probe_supported).toBe(true)
      expect(a.account_health?.probing).toBe(false)
      expect(a.account_health?.auto_probe).toBe(a.provider === "antigravity")
    }
  })

  test("the demo activity never shows a suspect account as stopped serving", async () => {
    const page = await demoFetch<ActivityEventsPage>("GET", "/api/events?limit=200&kind=account_health")
    for (const e of page.events) {
      const d = (e.detail ?? {}) as { state?: string; reason?: string | null; previous_state?: string; previous_reason?: string | null }
      expect(d.state === "suspect" && d.reason === "PERSISTENT_FAILURE").toBe(false)
      expect(d.previous_state === "suspect" && d.previous_reason === "PERSISTENT_FAILURE").toBe(false)
      expect(e.summary).not.toMatch(/suspect \(Stopped serving\)/)
    }
  })
})
