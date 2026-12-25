import { defineConfig, type Plugin } from "vitest/config"
import react from "@vitejs/plugin-react"

const SW_ENTRY = "sw"
// Public files the worker keeps for offline launches; anything missing is skipped at install.
const PUBLIC_PRECACHE = [
  "/manifest.webmanifest",
  "/favicon.svg",
  "/favicon-32x32.png",
  "/apple-touch-icon.png",
  "/brand/pill-router-lockup-on-dark.svg",
  "/brand/pill-router-lockup-on-light.svg",
  "/icon-192.png",
  "/icon-512.png",
  "/icon-maskable-512.png",
  "/fonts/InstrumentSans-latin.woff2",
  "/fonts/JetBrainsMono-latin.woff2",
]

// Stamps the service worker with this build's hash and the files it should keep for offline use.
function serviceWorkerManifest(): Plugin {
  let publicDir = ""
  return {
    name: "pill-router-sw-manifest",
    apply: "build",
    configResolved(config) {
      publicDir = config.publicDir
    },
    async generateBundle(_options, bundle) {
      const sw = Object.values(bundle).find((f) => f.type === "chunk" && f.isEntry && f.name === SW_ENTRY)
      if (!sw || sw.type !== "chunk") return
      if (!sw.code.includes("__SW_VERSION__") || !sw.code.includes("__SW_PRECACHE__")) this.error("service worker placeholders are missing")
      const built = Object.keys(bundle)
        .filter((f) => f !== sw.fileName && f.startsWith("assets/"))
        .map((f) => `/${f}`)
      const precache = ["/", ...[...built, ...PUBLIC_PRECACHE].sort()]
      const enc = new TextEncoder()
      const parts: Uint8Array[] = []
      for (const name of Object.keys(bundle).sort()) {
        const f = bundle[name]!
        parts.push(enc.encode(name), f.type === "chunk" ? enc.encode(f.code) : typeof f.source === "string" ? enc.encode(f.source) : f.source)
      }
      // Public files keep their names across builds, so their bytes go into the hash too:
      // a new icon, logo, font or manifest must still ship a new worker.
      if (!publicDir) this.error("the public directory is needed to version the service worker")
      let hashedPublic = 0
      for (const path of [...PUBLIC_PRECACHE].sort()) {
        const bytes = await this.fs.readFile(`${publicDir}${path}`).catch((err: unknown) => {
          const code = (err as { code?: unknown } | null)?.code
          if (code === "ENOENT") return null
          throw err
        })
        if (bytes) {
          hashedPublic++
          parts.push(enc.encode(path), bytes)
        }
      }
      if (hashedPublic === 0) this.error("no public precache files were read for service worker versioning")
      const all = new Uint8Array(parts.reduce((n, p) => n + p.length, 0))
      parts.reduce((at, p) => (all.set(p, at), at + p.length), 0)
      const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", all))
      const version = [...digest.slice(0, 6)].map((b) => b.toString(16).padStart(2, "0")).join("")
      sw.code = sw.code.replaceAll("__SW_VERSION__", () => version).replaceAll("__SW_PRECACHE__", () => JSON.stringify(precache))
      if (/^\s*import[\s{*"']/m.test(sw.code) || /\bimport\s*\(/.test(sw.code)) this.error("the service worker must build to a single classic script")
    },
  }
}

export default defineConfig({
  plugins: [react(), serviceWorkerManifest()],
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    rollupOptions: {
      input: {
        index: "index.html",
        [SW_ENTRY]: "src/sw/entry.ts",
      },
      output: {
        entryFileNames: (chunk: { name: string }) => (chunk.name === SW_ENTRY ? "sw.js" : "assets/[name]-[hash].js"),
        // Vendor code changes rarely; keep it apart from app code so each chunk caches and stays small.
        manualChunks(id: string) {
          if (!id.includes("node_modules")) return undefined
          if (/node_modules\/(react|react-dom|scheduler)\//.test(id)) return "react"
          if (id.includes("@ui-sdk/core/dist/page/agent")) return "ui-agent"
          if (id.includes("@ui-sdk/")) return "ui-sdk"
          return "vendor"
        },
      },
    },
  },
  server: {
    proxy: { "/api": "http://127.0.0.1:8317" },
  },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test/setup.ts"],
    css: false,
    // Half the CPUs, not vitest's run default of all but one. On a busy shared 4-CPU box, three workers
    // plus vitest's own process starve each other. Half leaves room for the main process and the host's
    // neighbours; the slowest single file sets the wall time on larger machines anyway. `--maxWorkers`
    // still overrides it.
    maxWorkers: "50%",
    // Time limits only end a test that hangs; they never say how fast a machine must be. The slowest test takes
    // 3 to 5 s, and nearly 60 s on a machine 10 times slower. Twice that leaves room, and a hang still ends far
    // inside CI's 15 minutes. `findBy…` and `waitFor` have their own, shorter limit in src/test/setup.ts.
    testTimeout: 120_000,
    hookTimeout: 60_000,
    // Stop after 40 failures. Vitest counts a failed `describe` group and a failed file as well as each test, so
    // failures spread one per file stop the run at about the 14th test. When a page comes up without its content,
    // every test on it waits its full 15 s, and together they can outlast CI's 15 minutes. Vitest prints the
    // reasons only at the end of the run, so a job cut off there would not show them. `--bail=0` runs everything.
    bail: 40,
  },
})
