import { screen, waitFor, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { expect, onTestFinished, vi } from "vitest"
import { demoFetch } from "../api/demo"
import { ApiError } from "../api/errors"

export interface Call {
  method: string
  url: string
  headers: Record<string, string>
  body: unknown
}

/** An override with its own HTTP status, shaped like the router's JSON. */
export class Reply {
  constructor(
    readonly status: number,
    readonly body: unknown
  ) {}
}
export const reply = (status: number, body: unknown) => new Reply(status, body)

export function stubFetchWithDemo(overrides: Record<string, unknown> = {}) {
  const calls: Call[] = []
  const fn = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input)
    const method = (init?.method ?? "GET").toUpperCase()
    const headers = (init?.headers ?? {}) as Record<string, string>
    const body = init?.body ? JSON.parse(String(init.body)) : undefined
    calls.push({ method, url, headers, body })
    const key = `${method} ${url.split("?")[0]}`
    if (key in overrides) {
      const set = overrides[key]
      // A function answers each call on its own, and may wait first.
      const o = typeof set === "function" ? await (set as (c: Call) => unknown)(calls[calls.length - 1]!) : set
      if (o instanceof Reply) return new Response(JSON.stringify(o.body), { status: o.status })
      return new Response(JSON.stringify(o), { status: 200 })
    }
    try {
      const data = await demoFetch(method, url, body)
      return new Response(JSON.stringify(data), { status: 200, headers: { "Content-Type": "application/json" } })
    } catch (e) {
      const err = e as ApiError
      return new Response(JSON.stringify({ error: { ...err.info, type: err.kind, message: err.message } }), { status: err.status || 500 })
    }
  })
  vi.stubGlobal("fetch", fn)
  return calls
}

/**
 * Undo what this test changes in the shared demo once it ends, pass, fail or timeout. Call it before the change:
 * a line at the end of the test never runs when the test stops halfway.
 */
export function undoAtEnd(undo: () => Promise<unknown>) {
  onTestFinished(async () => {
    try {
      await undo()
    } catch (e) {
      // The test stopped before it made the thing to delete.
      if (!(e instanceof ApiError && e.status === 404)) throw e
    }
  })
}

function groupTriggers(): HTMLElement[] {
  return screen.queryAllByRole("heading", { level: 3 }).flatMap((h) => within(h).queryAllByRole("button"))
}

/** Open every collapsed provider group (Accounts, banked resets): they start closed. */
export async function openGroups() {
  const user = userEvent.setup()
  await waitFor(() => expect(groupTriggers().length).toBeGreaterThan(0))
  for (const b of groupTriggers()) {
    if (b.getAttribute("aria-expanded") === "false") await user.click(b)
  }
}

const wallTriggers = () => screen.queryAllByRole("heading", { level: 4 }).flatMap((h) => within(h).queryAllByRole("button"))

/** Open every collapsed Wall group: every provider opens as a Wall with all groups closed. */
export async function openWallGroups() {
  const user = userEvent.setup()
  await waitFor(() => expect(wallTriggers().length).toBeGreaterThan(0))
  for (const b of wallTriggers()) {
    if (b.getAttribute("aria-expanded") === "false") await user.click(b)
  }
}

/** Switch one provider (by display name) from its Wall to the flat List: every row on screen. */
export async function showList(name: string) {
  const layout = await screen.findByRole("radiogroup", { name: `${name} layout` })
  await userEvent.setup().click(within(layout).getByRole("radio", { name: "List" }))
}
