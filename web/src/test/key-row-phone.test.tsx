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

    // Tablet and desktop keep the four-column row; key-meta is never styled outside the phone block.
    expect(css.replace(phone, "")).not.toContain("key-meta")
  })
})
