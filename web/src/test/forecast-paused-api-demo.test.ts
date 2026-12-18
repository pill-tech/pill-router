import { describe, expect, test } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, DetailedForecast } from "../api/types"

// Codex spills only onto `openai-api` and `azure-openai` (the `gpt-6-astra` route), so pausing both leaves it with
// no paid fallback, as in the router.
const setCaps = async (id: string, daily_cap_usd: number | null, monthly_cap_usd: number | null) => {
  const { providers } = await demoFetch<{ providers: ApiProvider[] }>("GET", "/api/providers")
  const p = providers.find((x) => x.id === id)!
  await demoFetch("PUT", `/api/providers/${id}`, { dialect: p.dialect, base_url: p.base_url, daily_cap_usd, monthly_cap_usd })
}

const codex = () => demoFetch<DetailedForecast>("GET", "/api/forecast?horizon_hours=48&provider=codex")

describe("demo forecast: a $0-cap API is no paid fallback", () => {
  test("with both of Codex's APIs paused its spill is outage, with no paid hour or spend", async () => {
    const before = await codex()
    expect(before.series.codex![0]!.outcome_without).toBe("paid_api")
    expect(before.paid_api.api_fallback_available).toBe(true)
    expect(before.paid_api.first_spill_at_without).not.toBeNull()
    expect(before.paid_api.total_spill_usd_without).toBeGreaterThan(0)

    // One paused API beside a usable one: still a paid fallback.
    await setCaps("openai-api", 0, 400)
    expect((await codex()).series.codex![0]!.outcome_without).toBe("paid_api")

    // $0 daily on one, $0 monthly on the other: no fallback left.
    await setCaps("azure-openai", 20, 0)
    const paused = await codex()
    expect(paused.series.codex![0]!.outcome_without).toBe("outage")
    expect(paused.paid_api).toMatchObject({
      api_fallback_available: false,
      first_spill_at_without: null,
      first_spill_at_with: null,
      total_spill_usd_without: 0,
      total_spill_usd_with: 0,
      saved_usd: 0,
    })
    // The paused APIs are still listed with their caps.
    expect(paused.paid_api.providers.find((x) => x.id === "openai-api")).toMatchObject({ daily_cap_usd: 0, monthly_cap_usd: 400 })
    expect(paused.paid_api.providers.find((x) => x.id === "azure-openai")).toMatchObject({ daily_cap_usd: 20, monthly_cap_usd: 0 })

    // No cap, or a cap above $0, is a fallback again.
    await setCaps("azure-openai", null, null)
    expect((await codex()).paid_api.api_fallback_available).toBe(true)
    await setCaps("openai-api", 0.01, 400)
    await setCaps("azure-openai", 0, null)
    const cents = await codex()
    expect(cents.series.codex![0]!.outcome_without).toBe("paid_api")
    expect(cents.paid_api.first_spill_at_without).not.toBeNull()
  })
})
