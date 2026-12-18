import { cleanup, render, screen } from "@testing-library/react"
import { readFileSync } from "node:fs"
import { afterEach, describe, expect, test, vi } from "vitest"
import { Access } from "../views/Access"
import { stubFetchWithDemo } from "./fetch-demo"

// Held in a variable so Vite leaves `new URL(…, import.meta.url)` alone (see brand-assets.test.tsx).
const HERE = import.meta.url

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

function appCss(): string {
  return new TextDecoder()
    .decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
    .replace(/\/\*[\s\S]*?\*\//g, "")
}

/** The stylesheet with every `@media` block removed (brace scan bounded by the input length). */
function withoutMedia(css: string): string {
  let out = ""
  let from = 0
  for (;;) {
    const at = css.indexOf("@media", from)
    if (at < 0) return out + css.slice(from)
    out += css.slice(from, at)
    const open = css.indexOf("{", at)
    if (open < 0) throw new Error("@media has no block")
    let depth = 1
    let i = open + 1
    while (depth > 0 && i < css.length) {
      if (css[i] === "{") depth++
      else if (css[i] === "}") depth--
      i++
    }
    if (depth > 0) throw new Error("unclosed @media block")
    from = i
  }
}

/** The body of the first `@media <query>` block that holds `marker` (brace scan bounded by the input length). */
function mediaBlock(css: string, query: string, marker: string): string {
  let from = 0
  for (;;) {
    const at = css.indexOf(`@media ${query}`, from)
    if (at < 0) throw new Error(`no @media ${query} block holds ${marker}`)
    const open = css.indexOf("{", at)
    if (open < 0) throw new Error(`@media ${query} has no block`)
    let depth = 1
    let i = open + 1
    while (depth > 0 && i < css.length) {
      if (css[i] === "{") depth++
      else if (css[i] === "}") depth--
      i++
    }
    if (depth > 0) throw new Error(`unclosed @media ${query} block`)
    const body = css.slice(open + 1, i - 1)
    if (body.includes(marker)) return body
    from = i
  }
}

/** Declarations of the single top-level rule whose selector is exactly `selector`. */
function rule(css: string, selector: string): string {
  const esc = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
  const hits = [...css.matchAll(new RegExp(`(?:^|[}\\s])${esc}\\s*\\{([^}]*)\\}`, "g"))]
  expect(hits, `one top-level ${selector} rule`).toHaveLength(1)
  return hits[0]![1]!
}

describe("Access › API key spend/cap or expiry stays on one line at every width", () => {
  test("key-meta never wraps: the base rule, outside any @media block, sets white-space: nowrap", () => {
    const base = withoutMedia(appCss())
    expect(rule(base, ".key-row .key-meta")).toMatch(/white-space: nowrap;/)
  })

  test("at ≥769px the meta track sizes to its widest value instead of a fixed 120px, shared across key rows", () => {
    const css = appCss()
    const wide = mediaBlock(css, "(min-width: 769px)", ".key-rows")

    const list = rule(wide, ".key-rows")
    expect(list).toMatch(/display: grid;/)
    expect(list).toMatch(/column-gap: 20px;/)
    expect(list.match(/grid-template-columns: ([^;]+);/)![1]).toBe(
      "minmax(0, 1fr) 120px minmax(120px, max-content) auto",
    )

    // Each API key row adopts the list's tracks, so names, model counts and caps line up row to row.
    const row = rule(wide, ".key-rows > .key-row")
    expect(row).toMatch(/grid-column: 1 \/ -1;/)
    expect(row).toMatch(/grid-template-columns: subgrid;/)

    // Subgrid is used only by that rule; MCP token rows keep their fixed tracks in the base .key-row.
    expect(css.match(/subgrid/g)).toHaveLength(1)
    expect(rule(withoutMedia(css), ".key-row")).toMatch(/grid-template-columns: minmax\(0, 1fr\) 120px 120px auto;/)

    // The shared grid never reaches phones or other lists: .key-rows is styled only in this block.
    expect(withoutMedia(css)).not.toContain("key-rows")
    expect(css.replace(wide, "")).not.toContain("key-rows")
  })

  test("the key list renders inside the shared .key-rows grid", async () => {
    stubFetchWithDemo()
    render(<Access />)
    const ci = (await screen.findByText("CI runner")).closest(".key-row") as HTMLElement
    const list = ci.parentElement!
    expect(list.classList.contains("rows")).toBe(true)
    expect(list.classList.contains("key-rows")).toBe(true)
    expect([...list.children].every((c) => c.classList.contains("key-row"))).toBe(true)

    // MCP token rows keep their own fixed four-column row (no subgrid outside a grid parent).
    const tokens = (await screen.findByText("Ops agent")).closest(".key-row")!.parentElement!
    expect(tokens.classList.contains("rows")).toBe(true)
    expect(tokens.classList.contains("key-rows")).toBe(false)
  })
})

describe("Access › an unbroken API key name stays inside the name track", () => {
  test("the base rule, outside any @media block, sets overflow-wrap: anywhere on .key-row .t b, with no ellipsis or nowrap", () => {
    const base = withoutMedia(appCss())
    const name = rule(base, ".key-row .t b")
    expect(name).toMatch(/overflow-wrap: anywhere;/)
    expect(name).not.toMatch(/text-overflow|white-space/)
    // The shared .row .t b rule is untouched, so other lists keep their names as they were.
    expect(rule(base, ".row .t b")).not.toMatch(/overflow-wrap|text-overflow|white-space/)
  })

  test("API key and MCP token names render as the .t b the rule targets", async () => {
    stubFetchWithDemo()
    render(<Access />)
    for (const label of ["CI runner", "Ops agent"]) {
      const b = await screen.findByText(label)
      expect(b.tagName).toBe("B")
      expect(b.parentElement!.classList.contains("t")).toBe(true)
      expect(b.closest(".key-row")).not.toBeNull()
    }
  })
})
