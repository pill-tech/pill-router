import type { Theme } from "../lib/theme"

export function Brand({ theme, className = "brand" }: { theme: Theme; className?: string }) {
  return (
    <img
      className={className}
      src={theme === "dark" ? "/brand/pill-router-lockup-on-dark.svg" : "/brand/pill-router-lockup-on-light.svg"}
      alt="pill router"
      width={1260}
      height={331}
    />
  )
}
