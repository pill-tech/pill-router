import { afterAll, beforeAll, describe, expect, test, vi } from "vitest"
import { isDemo } from "../api/client"
import { GROK_QA, SLOW_SWITCH, demoFetch } from "../api/demo"
import type { Account } from "../api/types"

// Hoisted above the imports: the demo loads under `?demo=grok`, as in the browser.
vi.hoisted(() => window.history.replaceState(null, "", "/?demo=grok"))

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
    expect(await account(GROK_QA.oldCli)).toMatchObject({ http_oauth_enabled: true, status: "error", needs_signin: false })
    expect(await account(GROK_QA.badFile)).toMatchObject({ http_oauth_enabled: true, status: "error", needs_signin: false })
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
