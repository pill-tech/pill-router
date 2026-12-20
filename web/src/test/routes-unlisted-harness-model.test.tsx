import { cleanup, render, screen, within } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ModelRoute, UnlistedHarnessModel } from "../api/types"
import { Routes, UnlistedNote } from "../views/Routes"
import { stubFetchWithDemo } from "./fetch-demo"

const unlisted: UnlistedHarnessModel = {
  model: "claude-opus-5-5",
  tier: 1,
  provider: "antigravity",
  harness_model: "gemini-9-flash-high",
  checked: 3,
  members: 24,
}

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  window.history.replaceState(null, "", "/")
})

describe("UnlistedNote", () => {
  test("names the model and how many accounts were checked, in plain words", () => {
    render(<UnlistedNote unlisted={unlisted} />)
    const note = screen.getByRole("note")
    expect(note).toHaveTextContent("Not offered")
    expect(within(note).getByText("gemini-9-flash-high")).toHaveClass("mono")
    expect(note).toHaveTextContent("3 of 24 accounts checked")
    // A warning, never Signal: the dot is ink.
    expect(note.querySelector(".dot-sig, .tag-crit")).toBeNull()
    expect(note.textContent).not.toMatch(/harness|discover|catalog/i)
  })

  test("a one-account pool reads in the singular", () => {
    render(<UnlistedNote unlisted={{ ...unlisted, checked: 1, members: 1 }} />)
    expect(screen.getByRole("note")).toHaveTextContent("1 of 1 account checked")
  })
})

describe("Routes: an explicit route whose tier asks for a model no account offers", () => {
  let route: ModelRoute
  beforeEach(async () => {
    const base = await demoFetch<ModelRoute>("GET", "/api/models/claude-opus-5-5")
    route = { ...base, unlisted_harness_models: [unlisted] }
    stubFetchWithDemo({ "GET /api/models/claude-opus-5-5": route })
    window.history.replaceState(null, "", "/routes?model=claude-opus-5-5")
  })

  test("warns on that tier only and keeps the route as it is", async () => {
    render(<Routes />)
    const tiers = await screen.findByRole("list", { name: "Tiers for claude-opus-5-5" }, { timeout: 5000 })
    const steps = within(tiers).getAllByRole("listitem")
    expect(steps).toHaveLength(route.tiers.length)
    const [first, second] = steps as [HTMLElement, HTMLElement]
    const notes = within(tiers).getAllByRole("note")
    expect(notes).toHaveLength(1)
    const note = notes[0] as HTMLElement
    expect(second).toContainElement(note)
    expect(note).toHaveTextContent("gemini-9-flash-high")
    expect(within(first).queryByRole("note")).toBeNull()
    // Still editable like any other route.
    expect(screen.getByRole("button", { name: "Edit" })).toBeInTheDocument()
  })

  test("an older router sending no field shows nothing", async () => {
    const older: ModelRoute = { ...route }
    delete older.unlisted_harness_models
    stubFetchWithDemo({ "GET /api/models/claude-opus-5-5": older })
    render(<Routes />)
    await screen.findByRole("list", { name: "Tiers for claude-opus-5-5" }, { timeout: 5000 })
    expect(screen.queryByRole("note")).toBeNull()
  })
})
