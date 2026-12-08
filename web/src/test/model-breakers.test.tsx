import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, ModelBreakerHealth, ModelRoute, ProviderHealth, RouteTestReport } from "../api/types"
import { modelBreakerOpen } from "../lib/breakers"
import { Accounts, ProviderRow, breakerLabel } from "../views/Accounts"
import { isProviderUp } from "../views/Overview"
import { Routes } from "../views/Routes"
import { stubFetchWithDemo } from "./fetch-demo"

const health = (over: Partial<ProviderHealth> = {}): ProviderHealth => ({
  id: "shared",
  name: "Shared",
  dialect: "openai_chat",
  enabled: true,
  breaker: "closed",
  open_until: null,
  consecutive_failures: 0,
  ewma_ttft_ms: null,
  in_flight: 0,
  spend_today_usd: 0,
  spend_month_usd: 0,
  daily_cap_usd: null,
  monthly_cap_usd: null,
  key_count: 1,
  key_hints: [],
  available: true,
  skip_reason: null,
  ...over,
})

const provider = (h: ProviderHealth | undefined, over: Partial<ApiProvider> = {}): ApiProvider => ({
  id: "shared",
  name: "Shared",
  dialect: "openai_chat",
  base_url: "https://example.invalid/v1",
  enabled: true,
  headers: {},
  model_aliases: {},
  daily_cap_usd: null,
  monthly_cap_usd: null,
  weight: 1,
  priority: 0,
  keys: [],
  health: h,
  ...over,
})

const mb = (model: string, breaker: ModelBreakerHealth["breaker"], probe_in_flight = false): ModelBreakerHealth => ({
  model,
  breaker,
  open_until: null,
  consecutive_failures: 5,
  probe_in_flight,
})

describe("provider breaker label", () => {
  test("counts open models and names them in the tooltip", () => {
    const one = breakerLabel(provider(health({ breaker: "open", model_breakers: [mb("model-a", "open")] })))
    expect(one).toEqual({ text: "1 model open", crit: true, title: "model-a", models: ["model-a"] })
    const two = breakerLabel(
      provider(health({ breaker: "open", model_breakers: [mb("model-a", "open"), mb("model-b", "open"), mb("model-c", "half_open")] })),
    )
    expect(two).toEqual({ text: "2 models open", crit: true, title: "model-a, model-b", models: ["model-a", "model-b"] })
  })

  test("probing models are not critical", () => {
    const b = breakerLabel(provider(health({ breaker: "half_open", model_breakers: [mb("model-a", "half_open", true)] })))
    expect(b).toEqual({ text: "1 model probing", crit: false, title: "model-a", models: ["model-a"] })
  })

  test("a provider-wide reason wins over model breakers", () => {
    const b = breakerLabel(
      provider(health({ available: false, skip_reason: "DAILY_SPEND_CAP", model_breakers: [mb("model-a", "open")] })),
    )
    expect(b).toEqual({ text: "Daily cap reached", crit: true })
    expect(breakerLabel(provider(health(), { enabled: false })).text).toBe("Disabled")
    expect(breakerLabel(provider(undefined)).text).toBe("—")
  })

  test("falls back to the provider breaker without model breakers", () => {
    expect(breakerLabel(provider(health({ breaker: "open", skip_reason: "BREAKER_OPEN", available: false }))).text).toBe("Breaker open")
    expect(breakerLabel(provider(health({ breaker: "half_open" }))).text).toBe("Probing")
    expect(breakerLabel(provider(health({ model_breakers: [] }))).text).toBe("Healthy")
    expect(breakerLabel(provider(health({ model_breakers: [{ ...mb("model-a", "closed"), consecutive_failures: 1 }] }))).text).toBe("Healthy")
  })
})

describe("route tier member breaker", () => {
  test("only the route's upstream model counts", () => {
    const p = provider(health({ model_breakers: [mb("model-a", "open")] }), { model_aliases: { "route-a2": "model-a" } })
    expect(modelBreakerOpen(p, "model-a")).toBe(true)
    expect(modelBreakerOpen(p, "route-a2")).toBe(true)
    expect(modelBreakerOpen(p, "model-b")).toBe(false)
    expect(modelBreakerOpen(undefined, "model-a")).toBe(false)
  })

  test("a half-open model blocks only while its probe is out", () => {
    expect(modelBreakerOpen(provider(health({ model_breakers: [mb("model-a", "half_open", true)] })), "model-a")).toBe(true)
    expect(modelBreakerOpen(provider(health({ model_breakers: [mb("model-a", "half_open", false)] })), "model-a")).toBe(false)
  })
})

describe("demo per-model breaker", () => {
  test("Azure OpenAI stays available with one model's breaker open", async () => {
    const { providers } = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
    const azure = providers.find((p) => p.id === "azure-openai")!
    expect(azure.health?.available).toBe(true)
    expect(azure.health?.skip_reason).toBeNull()
    expect(azure.health?.model_breakers?.map((b) => [b.model, b.breaker])).toEqual([["gpt-6-astra-prod", "open"]])
    expect(breakerLabel(azure).text).toBe("1 model open")
    expect(modelBreakerOpen(azure, "gpt-6-astra")).toBe(true)
  })

  test("the route test skips the provider only for the broken model", async () => {
    const broken = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "gpt-6-astra" })
    expect(broken.api_tiers.flatMap((t) => t.pool_skipped)).toContainEqual(["azure-openai", "BREAKER_OPEN"])
    expect(broken.chain).not.toContain("api:azure-openai")
    const sibling = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "gpt-6-astra-mini" })
    expect(sibling.api_tiers.flatMap((t) => t.pool_skipped)).toEqual([])
    expect(sibling.chain).toContain("api:azure-openai")
    expect(sibling.selected).toBe("api:azure-openai")
  })
})

const route = (model: string, providers: string[]): ModelRoute => ({
  model,
  aliases: [],
  image_generation: false,
  tiers: [{ name: null, strategy: "strict_priority", target: { kind: "api_provider_pool", providers } }],
})

describe("custom API up count", () => {
  const routes = [route("model-a", ["shared"]), route("model-b", ["shared", "other"]), route("model-c", ["other"])]

  test("an API no route uses yet counts as up", () => {
    expect(isProviderUp(provider(health()), [])).toBe(true)
    expect(isProviderUp(provider(health(), { id: "unused" }), routes)).toBe(true)
  })

  test("one broken model of two leaves it up; all broken takes it down", () => {
    expect(isProviderUp(provider(health({ model_breakers: [mb("model-a", "open")] })), routes)).toBe(true)
    expect(isProviderUp(provider(health({ model_breakers: [mb("model-a", "open"), mb("model-b", "open")] })), routes)).toBe(false)
  })

  test("provider-wide refusal and disabled count as down", () => {
    expect(isProviderUp(provider(health({ available: false, skip_reason: "DAILY_SPEND_CAP" })), routes)).toBe(false)
    expect(isProviderUp(provider(health(), { enabled: false }), routes)).toBe(false)
  })
})

describe("rendered breaker state", () => {
  beforeEach(() => {
    stubFetchWithDemo()
  })
  afterEach(() => {
    vi.unstubAllGlobals()
    window.history.replaceState(null, "", "/")
  })

  test("the Accounts tag counts open models and names them", async () => {
    render(<Accounts />)
    const tag = await screen.findByText("1 model open", undefined, { timeout: 5000 })
    expect(tag).toHaveClass("tag-crit")
    expect(tag).toHaveAttribute("title", "gpt-6-astra-prod")
  })

  const azureRow = async () => {
    let row: Element | undefined
    await waitFor(
      () => {
        row = [...document.querySelectorAll(".mrows .m")].find((m) => m.textContent?.includes("Azure OpenAI"))
        expect(row).toBeDefined()
      },
      { timeout: 5000 }
    )
    return row!
  }

  test("a route tier marks the provider only for the broken model", async () => {
    window.history.replaceState(null, "", "/routes?model=gpt-6-astra")
    const broken = render(<Routes />)
    const row = await azureRow()
    expect(row).toHaveClass("off")
    expect(row.textContent).toContain("Breaker open")
    broken.unmount()

    window.history.replaceState(null, "", "/routes?model=gpt-6-astra-mini")
    render(<Routes />)
    const sibling = await azureRow()
    expect(sibling).not.toHaveClass("off")
    expect(sibling.textContent).not.toContain("Breaker open")
  })
})

describe("degraded model names on the provider row", () => {
  const row = (p: ApiProvider) => render(<ProviderRow p={p} onEdit={() => {}} />).container

  test("a single broken model is named on screen, not only in the tooltip", () => {
    const c = row(provider(health({ breaker: "open", model_breakers: [mb("model-a", "open")] })))
    const names = c.querySelector(".mb-models .mono")
    expect(names).not.toBeNull()
    expect(names).toHaveTextContent(/^model-a$/)
    expect(names).toHaveAttribute("translate", "no")
    expect(screen.queryByRole("button", { expanded: false })).toBeNull()
  })

  test("three or more show two names and a toggle for the rest", () => {
    const c = row(
      provider(
        health({
          breaker: "half_open",
          model_breakers: [mb("model-a", "half_open", true), mb("model-b", "half_open"), mb("model-c", "half_open")],
        }),
      ),
    )
    const names = () => c.querySelector(".mb-models .mono")!.textContent
    expect(screen.getByText("3 models probing")).toHaveAttribute("title", "model-a, model-b, model-c")
    expect(names()).toBe("model-a, model-b")
    const toggle = screen.getByRole("button", { name: "+1 more model on Shared" })
    expect(toggle).toHaveAttribute("type", "button")
    expect(toggle).toHaveAttribute("aria-expanded", "false")
    expect(toggle).toHaveTextContent(/^\+1 more$/)

    fireEvent.click(toggle)
    expect(names()).toBe("model-a, model-b, model-c")
    expect(toggle).toHaveAttribute("aria-expanded", "true")
    expect(toggle).toHaveTextContent(/^Show less$/)
    expect(toggle).toHaveAccessibleName("Show less for Shared")

    fireEvent.click(toggle)
    expect(names()).toBe("model-a, model-b")
    expect(toggle).toHaveAttribute("aria-expanded", "false")
    expect(toggle).toHaveTextContent(/^\+1 more$/)
    expect(toggle).toHaveAccessibleName("+1 more model on Shared")
  })

  test("the toggle names the row and counts in plural past one hidden model", () => {
    row(
      provider(
        health({
          breaker: "open",
          model_breakers: ["model-a", "model-b", "model-c", "model-d"].map((m) => mb(m, "open")),
        }),
        { name: "" },
      ),
    )
    const toggle = screen.getByRole("button", { expanded: false })
    expect(toggle).toHaveTextContent(/^\+2 more$/)
    expect(toggle).toHaveAccessibleName("+2 more models on shared")
  })

  test("a healthy provider has no degraded-model line", () => {
    const c = row(provider(health()))
    expect(screen.getByText("Healthy")).toBeInTheDocument()
    expect(c.querySelector(".mb-models")).toBeNull()
    expect(c.querySelector(".c3")!.children).toHaveLength(1)
  })
})
