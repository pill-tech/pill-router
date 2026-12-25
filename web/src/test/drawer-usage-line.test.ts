import { expect, test } from "vitest"
import type { UsageTotals } from "../api/types"
import { usageLine } from "../components/AccountDrawer"

const usage: UsageTotals = {
  requests: 2,
  input_tokens: 100,
  output_tokens: 400,
  reasoning_tokens: 300,
  cache_read_tokens: 200,
  cache_write_tokens: 50,
  cache_hit_rate: 0.5,
  api_equiv_usd: 1,
  actual_api_usd: 0,
}

test("the token total counts reasoning once, inside the output", () => {
  expect(usageLine(usage, false)).toBe("2 requests · 750 tokens · 50% cached")
  expect(usageLine({ ...usage, reasoning_tokens: 0 }, false)).toBe(usageLine(usage, false))
})
