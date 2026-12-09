import { render, screen, waitFor, within } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest"
import { demoFetch } from "../api/demo"
import type { ApiProvider, Attention, CreditAttention, CreditWarning, ProviderHealth } from "../api/types"
import { ProviderRow } from "../views/Accounts"
import { Overview, creditBanner, isProviderUp } from "../views/Overview"
import { stubFetchWithDemo } from "./fetch-demo"

const warning = (over: Partial<CreditWarning> = {}): CreditWarning => ({
  kind: "low_credit",
  model: "big-model",
  at: "2026-12-09T10:00:00Z",
  message: "Insufficient credit for the request reservation: requires 1371669, available 1151431",
  upstream_status: 402,
  ...over,
})

const health = (over: Partial<ProviderHealth> = {}): ProviderHealth => ({
  id: "usdc",
  name: "Prepaid API",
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
  key_count: 2,
  key_hints: [],
  available: true,
  skip_reason: null,
  ...over,
})

const provider = (h: ProviderHealth | undefined, over: Partial<ApiProvider> = {}): ApiProvider => ({
  id: "usdc",
  name: "Prepaid API",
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

describe("credit warnings", () => {
  test("a low-credit provider still counts as up", () => {
    expect(isProviderUp(provider(health({ credit_warning: warning() })), [])).toBe(true)
  })

  test("banner wording names the provider and the kind", () => {
    expect(creditBanner(provider(health({ credit_warning: warning() })))).toBe("Prepaid API is low on credit")
    expect(creditBanner(provider(health({ credit_warning: warning({ kind: "exhausted" }) })))).toBe("Prepaid API is out of credit")
    expect(creditBanner(provider(health(), { name: "" }))).toBeNull()
    expect(creditBanner(provider(health({ credit_warning: null })))).toBeNull()
  })

  test("the Accounts row shows a credit badge with the upstream message as its title", () => {
    const { container, unmount } = render(<ProviderRow p={provider(health({ credit_warning: warning() }))} onEdit={() => {}} />)
    const tag = within(container as HTMLElement).getByText("Low credit")
    expect(tag).toHaveClass("tag", "tag-crit")
    expect(tag).toHaveAttribute("title", warning().message)
    unmount()

    render(<ProviderRow p={provider(health({ credit_warning: warning({ kind: "exhausted" }) }))} onEdit={() => {}} />)
    expect(screen.getByText("Out of credit")).toHaveClass("tag-crit")
  })

  test("no badge without a warning", () => {
    render(<ProviderRow p={provider(health())} onEdit={() => {}} />)
    expect(screen.queryByText("Low credit")).toBeNull()
    expect(screen.queryByText("Out of credit")).toBeNull()
  })
})

describe("Overview credit banner", () => {
  beforeEach(async () => {
    const demo = (await demoFetch("GET", "/api/providers", undefined)) as { providers: ApiProvider[] }
    const [first, ...rest] = demo.providers
    const flagged: ApiProvider = {
      ...first!,
      health: { ...(first!.health ?? health()), available: true, credit_warning: warning({ model: "big-model" }) },
    }
    stubFetchWithDemo({ "GET /api/providers": { providers: [flagged, ...rest] } })
    window.history.replaceState(null, "", "/")
  })
  afterEach(() => vi.unstubAllGlobals())

  test("shows the provider, the affected model and a link to accounts", async () => {
    render(<Overview />)
    const alert = await waitFor(() => {
      const a = screen.getAllByRole("alert").find((el) => el.textContent?.includes("low on credit"))
      expect(a).toBeDefined()
      return a!
    })
    expect(alert).toHaveClass("attn")
    expect(within(alert).getByText("big-model")).toHaveAttribute("translate", "no")
    expect(within(alert).getByRole("link", { name: "Open accounts" })).toHaveAttribute("href", "/accounts")
  })
})

describe("attention types", () => {
  test("credit attention items type-check and are not account flags", () => {
    const items: Attention[] = [
      { kind: "low_credit", provider_id: "usdc", provider_name: "Prepaid API", model: "big-model", message: "m", at: "2026-12-09T10:00:00Z" },
      { kind: "credit_exhausted", provider_id: "usdc", provider_name: "Prepaid API", model: "other", message: "m", at: "2026-12-09T10:00:00Z" },
      { kind: "needs_signin", account_id: "a", provider: "claude_code" },
    ]
    const credit = items.filter((a): a is CreditAttention => a.kind === "low_credit" || a.kind === "credit_exhausted")
    expect(credit.map((a) => a.model)).toEqual(["big-model", "other"])
  })
})
