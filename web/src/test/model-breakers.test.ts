import { describe, expect, test } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, ModelBreakerHealth, ProviderHealth, RouteTestReport } from "../api/types"
import { breakerLabel } from "../views/Accounts"
import { modelBreakerOpen } from "../views/Routes"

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
    expect(one).toEqual({ text: "1 model open", crit: true, title: "model-a" })
    const two = breakerLabel(
      provider(health({ breaker: "open", model_breakers: [mb("model-a", "open"), mb("model-b", "open"), mb("model-c", "half_open")] })),
    )
    expect(two).toEqual({ text: "2 models open", crit: true, title: "model-a, model-b" })
  })

  test("probing models are not critical", () => {
    const b = breakerLabel(provider(health({ breaker: "half_open", model_breakers: [mb("model-a", "half_open", true)] })))
    expect(b).toEqual({ text: "1 model probing", crit: false, title: "model-a" })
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
    const r = await demoFetch<RouteTestReport>("POST", "/api/route/test", { model: "gpt-6-astra" })
    expect(r.api_tiers.flatMap((t) => t.pool_skipped)).toContainEqual(["azure-openai", "BREAKER_OPEN"])
    expect(r.chain).not.toContain("api:azure-openai")
  })
})
