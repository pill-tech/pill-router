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

/** The body of the first `@media <query>` block that holds `marker`. */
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

describe("Access › API key row keeps spend/cap or expiry on phones", () => {
  test("the spend/cap and expiry cells carry key-meta; the model-count cell does not", async () => {
    stubFetchWithDemo()
    render(<Access />)
    const ci = (await screen.findByText("CI runner")).closest(".key-row") as HTMLElement
    const laptop = screen.getByText("Laptop").closest(".key-row") as HTMLElement

    expect(ci.querySelector(".key-meta")!.textContent).toBe("$6.40 of $50")
    expect(laptop.querySelector(".key-meta")!.textContent).toBe("No expiry")

    for (const row of [ci, laptop]) {
      const opts = [...row.querySelectorAll(".opt")]
      expect(opts).toHaveLength(2)
      const [models, meta] = opts
      expect(models!.textContent).toMatch(/^(All models|\d+ models?)$/)
      expect(models!.classList.contains("key-meta")).toBe(false)
      expect(meta!.classList.contains("key-meta")).toBe(true)
      expect(meta!.classList.contains("num")).toBe(true)
      expect(meta!.classList.contains("mu")).toBe(true)
    }
  })

  test("at ≤768px key-meta drops to its own full-width second line and the model count stays hidden", () => {
    const css = new TextDecoder()
      .decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
      .replace(/\/\*[\s\S]*?\*\//g, "")
    const phone = mediaBlock(css, "(max-width: 768px)", ".key-row .key-meta")

    expect(phone).toMatch(/\.key-row \.opt \{\s*display: none;\s*\}/)
    const meta = phone.match(/\.key-row \.key-meta \{([^}]*)\}/)![1]!
    expect(meta).toMatch(/display: block;/)
    expect(meta).toMatch(/grid-column: 1 \/ -1;/)
    expect(meta).toMatch(/grid-row: 2;/)
    expect(meta).toMatch(/white-space: nowrap;/)
    // Same specificity as `.key-row .opt`, so it must come after it to win.
    expect(phone.indexOf(".key-row .key-meta")).toBeGreaterThan(phone.indexOf(".key-row .opt {"))

    // The shared key-list grid is tablet/desktop only, so phones keep the row's own two columns.
    expect(phone).not.toContain("key-rows")

    // Outside the phone block key-meta only ever gets the no-wrap rule (see key-row-meta.test.tsx).
    const rest = css.replace(phone, "")
    expect(rest.match(/[^{}]*key-meta[^{}]*\{[^}]*\}/g)!.map((r) => r.trim().replace(/\s+/g, " "))).toEqual([
      ".key-row .key-meta { white-space: nowrap; }",
    ])
  })
})

describe("Access › MCP token row keeps scope and expiry on phones", () => {
  test("token rows carry token-row and both optional cells carry key-meta", async () => {
    stubFetchWithDemo()
    render(<Access />)
    const ops = (await screen.findByText("Ops agent")).closest(".key-row") as HTMLElement
    const dash = screen.getByText("Dashboard").closest(".key-row") as HTMLElement
    const ci = (await screen.findByText("CI runner")).closest(".key-row") as HTMLElement

    for (const row of [ops, dash]) {
      expect(row.classList.contains("token-row")).toBe(true)
      const opts = [...row.querySelectorAll(".opt")]
      expect(opts).toHaveLength(2)
      for (const cell of opts) expect(cell.classList.contains("key-meta")).toBe(true)
    }

    const [opsScope, opsExpiry] = [...ops.querySelectorAll(".opt")]
    expect(opsScope!.querySelector(".tag.tag-line")!.textContent).toBe("Admin")
    expect(opsExpiry!.textContent).toBe("No expiry")

    const [dashScope, dashExpiry] = [...dash.querySelectorAll(".opt")]
    expect(dashScope!.querySelector(".tag.tag-mu")!.textContent).toBe("Read only")
    expect(dashExpiry!.textContent).toMatch(/^Expires /)

    expect(ci.classList.contains("token-row")).toBe(false)
  })

  test("at ≤768px the scope tag and expiry share row 2 under the name; token-row is phone-only", () => {
    const css = new TextDecoder()
      .decode(readFileSync(decodeURIComponent(new URL("../styles/app.css", HERE).pathname)))
      .replace(/\/\*[\s\S]*?\*\//g, "")
    const phone = mediaBlock(css, "(max-width: 768px)", ".token-row")

    expect(phone).toMatch(/\.token-row \{\s*grid-template-columns: auto minmax\(0, 1fr\) auto;\s*\}/)
    expect(phone).toMatch(/\.token-row \.t \{\s*grid-column: 1 \/ 3;\s*\}/)
    expect(phone).toMatch(/\.token-row \.key-meta \{\s*grid-column: auto;\s*\}/)
    // Same specificity as the key-row rules, so each must come after its counterpart to win.
    expect(phone.indexOf(".token-row .key-meta")).toBeGreaterThan(phone.indexOf(".key-row .key-meta {"))
    expect(phone.indexOf(".token-row {")).toBeGreaterThan(phone.indexOf(".key-row {"))

    // Tablet and desktop keep the four-column row.
    expect(css.replace(phone, "")).not.toContain("token-row")
  })
})
