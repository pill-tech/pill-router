import { render, screen } from "@testing-library/react"
import { readFileSync } from "node:fs"
import { describe, expect, test } from "vitest"
import indexHtml from "../../index.html?raw"
import manifestRaw from "../../public/manifest.webmanifest?raw"
import { Brand } from "../components/Brand"

const PUBLIC = "../../public"
const atPublic = (globKey: string) => globKey.slice(PUBLIC.length)
const publicFiles = new Set(Object.keys(import.meta.glob("../../public/**/*")).map(atPublic))
const svgs = Object.fromEntries(
  Object.entries(import.meta.glob<string>("../../public/**/*.svg", { query: "?raw", import: "default", eager: true })).map(([key, svg]) => [atPublic(key), svg]),
)
const LOCKUP = { dark: "/brand/pill-router-lockup-on-dark.svg", light: "/brand/pill-router-lockup-on-light.svg" } as const

const parseSvg = (path: string) => new DOMParser().parseFromString(svgs[path]!, "image/svg+xml")

function viewBoxRatio(path: string) {
  const [, , w, h] = parseSvg(path).documentElement.getAttribute("viewBox")!.split(/\s+/).map(Number)
  return w! / h!
}

// Held in a variable so Vite doesn't rewrite `new URL(…, import.meta.url)` into an asset URL, and passed
// to node:fs as a path string because jsdom swaps in its own URL class, which node:fs rejects.
const HERE = import.meta.url

// PNG: 8-byte signature, then IHDR with big-endian width/height at bytes 16-23 and colour type at byte 25.
function pngHeader(path: string) {
  const bytes = readFileSync(decodeURIComponent(new URL(`${PUBLIC}${path}`, HERE).pathname))
  expect([...bytes.subarray(0, 8)], `${path} signature`).toEqual([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  return { width: view.getUint32(16), height: view.getUint32(20), colourType: bytes[25] }
}
const RGB = 2
const RGBA = 6

describe("brand assets", () => {
  test("index.html links exactly the three icons, and each one ships", () => {
    const doc = new DOMParser().parseFromString(indexHtml, "text/html")
    const hrefs = [...doc.querySelectorAll('link[rel~="icon"], link[rel="apple-touch-icon"]')].map((link) => link.getAttribute("href"))
    expect(hrefs.sort()).toEqual(["/apple-touch-icon.png", "/favicon-32x32.png", "/favicon.svg"])
    for (const href of hrefs) expect(publicFiles.has(href!), href!).toBe(true)
  })

  test("PNG icons are the size and kind they are declared as", () => {
    const manifest = JSON.parse(manifestRaw) as { icons: { src: string; sizes: string; type: string; purpose: string }[] }
    const pngs = manifest.icons.filter((icon) => icon.type === "image/png")
    expect(pngs.length).toBeGreaterThan(0)
    for (const icon of pngs) {
      expect(publicFiles.has(icon.src), icon.src).toBe(true)
      const { width, height, colourType } = pngHeader(icon.src)
      expect(`${width}x${height}`, icon.src).toBe(icon.sizes)
      // Maskable icons fill their own background; "any" icons are transparent cutouts.
      expect(colourType, icon.src).toBe(icon.purpose === "maskable" ? RGB : RGBA)
    }
    expect(pngHeader("/apple-touch-icon.png")).toEqual({ width: 180, height: 180, colourType: RGB })
    expect(pngHeader("/icon-maskable-512.png")).toEqual({ width: 512, height: 512, colourType: RGB })
    expect(pngHeader("/favicon-32x32.png")).toMatchObject({ width: 32, height: 32 })
  })

  test.each(["dark", "light"] as const)("Brand on %s renders its lockup at the lockup's own proportions", (theme) => {
    render(<Brand theme={theme} />)
    const img = screen.getByRole("img", { name: "pill router" })
    const src = img.getAttribute("src")!
    expect(src).toBe(LOCKUP[theme])
    expect(publicFiles.has(src), src).toBe(true)
    const rendered = Number(img.getAttribute("width")) / Number(img.getAttribute("height"))
    const drawn = viewBoxRatio(src)
    expect(Math.abs(rendered - drawn) / drawn).toBeLessThan(0.01)
  })

  test("both lockups carry the two Signal antenna tips", () => {
    for (const path of Object.values(LOCKUP)) {
      const tips = [...parseSvg(path).querySelectorAll("circle")].filter(
        (c) => c.getAttribute("fill")?.toUpperCase() === "#FF4019" && Number(c.getAttribute("r")) === 28 && Number(c.getAttribute("cy")) === -286,
      )
      expect(tips.map((c) => Number(c.getAttribute("cx"))).sort((a, b) => a - b), path).toEqual([-124, 124])
    }
  })

  test("every url(#id) resolves in its own file, and lockup ids never collide", () => {
    for (const path of ["/favicon.svg", ...Object.values(LOCKUP)]) {
      const ids = new Set([...parseSvg(path).querySelectorAll("[id]")].map((el) => el.id))
      const refs = [...svgs[path]!.matchAll(/url\(#([^)]+)\)/g)].map((m) => m[1]!)
      expect(refs.length, path).toBeGreaterThan(0)
      for (const ref of refs) expect(ids.has(ref), `${path} url(#${ref})`).toBe(true)
    }
    const lockupIds = Object.values(LOCKUP).flatMap((path) => [...parseSvg(path).querySelectorAll("[id]")].map((el) => el.id))
    expect(new Set(lockupIds).size).toBe(lockupIds.length)
  })
})
