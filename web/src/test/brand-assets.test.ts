import { describe, expect, test } from "vitest"
import indexHtml from "../../index.html?raw"
import manifestRaw from "../../public/manifest.webmanifest?raw"

const publicFiles = new Set(Object.keys(import.meta.glob("../../public/**/*")).map((path) => path.replace("../../public", "")))
const lockups = import.meta.glob<string>("../../public/brand/pill-router-lockup-on-*.svg", { query: "?raw", import: "default", eager: true })

describe("brand assets", () => {
  test("every icon the manifest and index.html point at ships in public/", () => {
    const manifest = JSON.parse(manifestRaw) as { icons: { src: string }[] }
    const linked = [...indexHtml.matchAll(/<link rel="(?:icon|apple-touch-icon)" href="([^"]+)"/g)].map((m) => m[1]!)
    expect(linked.length).toBeGreaterThan(0)
    for (const src of [...manifest.icons.map((icon) => icon.src), ...linked]) {
      expect(publicFiles.has(src), src).toBe(true)
    }
  })

  test("both lockups share the frame the portal Brand renders them in", () => {
    expect(Object.keys(lockups).sort()).toEqual([
      "../../public/brand/pill-router-lockup-on-dark.svg",
      "../../public/brand/pill-router-lockup-on-light.svg",
    ])
    for (const [path, svg] of Object.entries(lockups)) {
      const viewBox = svg.match(/<svg [^>]*viewBox="([^"]+)"/)?.[1]
      expect(viewBox, path).toBe("0 -24 1259.77 331.4")
      const [, , w, h] = viewBox!.split(" ").map(Number)
      // Brand.tsx renders at 1260×331; keep the aspect ratio within 1%.
      expect(Math.abs(w! / h! - 1260 / 331) / (1260 / 331), path).toBeLessThan(0.01)
      expect(svg, path).toContain('aria-label="pill router"')
      expect(svg.match(/<circle cx="-?124" cy="-286" r="28" fill="#FF4019"/g)?.length, `${path} antenna tips`).toBe(2)
    }
  })

  test("lockup gradient ids never collide", () => {
    const ids = Object.values(lockups).flatMap((svg) => [...svg.matchAll(/ id="([^"]+)"/g)].map((m) => m[1]))
    expect(ids.length).toBeGreaterThan(0)
    expect(new Set(ids).size).toBe(ids.length)
  })
})
