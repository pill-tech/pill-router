import { useCallback, useEffect, useState } from "react"

export type Theme = "dark" | "light"
const KEY = "pill-router-theme"

// Keep in step with the pre-paint script in index.html so a launch never flashes the wrong status bar.
export const THEME_COLOR: Record<Theme, string> = { dark: "#121311", light: "#F4F4F1" }

function initial(): Theme {
  const t = document.documentElement.dataset.theme
  if (t === "light" || t === "dark") return t
  return window.matchMedia?.("(prefers-color-scheme: light)").matches ? "light" : "dark"
}

export function useTheme(): [Theme, (t: Theme) => void] {
  const [theme, setThemeState] = useState<Theme>(initial)
  useEffect(() => {
    document.documentElement.dataset.theme = theme
    document.querySelector('meta[name="theme-color"]')?.setAttribute("content", THEME_COLOR[theme])
  }, [theme])
  const setTheme = useCallback((t: Theme) => {
    setThemeState(t)
    try {
      localStorage.setItem(KEY, t)
    } catch {
      /* storage can be unavailable in private windows */
    }
  }, [])
  return [theme, setTheme]
}
