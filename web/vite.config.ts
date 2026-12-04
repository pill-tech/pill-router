import { defineConfig } from "vitest/config"
import react from "@vitejs/plugin-react"

export default defineConfig({
  plugins: [react()],
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    rollupOptions: {
      output: {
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
  },
})
