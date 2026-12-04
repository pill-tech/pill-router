import { useCallback, useEffect, useState } from "react"

export type Theme = "dark" | "light"
const KEY = "pill-router-theme"

function initial(): Theme {
  const t = document.documentElement.dataset.theme
  if (t === "light" || t === "dark") return t
  return window.matchMedia?.("(prefers-color-scheme: light)").matches ? "light" : "dark"
}

export function useTheme(): [Theme, (t: Theme) => void] {
  const [theme, setThemeState] = useState<Theme>(initial)
  useEffect(() => {
    document.documentElement.dataset.theme = theme
    document.querySelector('meta[name="theme-color"]')?.setAttribute("content", theme === "dark" ? "#121311" : "#F4F4F1")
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
