import { describe, expect, test } from "vitest"
import { bucketLabel, httpOauthAllowed, skipReason, until, usd } from "../lib/format"

describe("format", () => {
  test("bucket labels read in plain words", () => {
    expect(bucketLabel("five_hour")).toBe("5 hour")
    expect(bucketLabel("seven_day")).toBe("Weekly")
    expect(bucketLabel("seven_day", "muse")).toBe("Allowance")
    expect(bucketLabel("scoped_weekly:fable")).toBe("Fable weekly")
    expect(bucketLabel("family_seven_day:gemini_argon")).toBe("Gemini Argon")
    expect(bucketLabel("family_five_hour:claude_gpt")).toBe("Claude + GPT 5h")
  })

  test("countdowns", () => {
    const now = Date.parse("2026-12-04T10:00:00Z")
    expect(until("2026-12-04T11:05:00Z", now)).toBe("1h 05m")
    expect(until("2026-12-05T16:00:00Z", now)).toBe("1d 6h")
    expect(until("2026-12-04T09:00:00Z", now)).toBe("now")
    expect(until(null, now)).toBe("—")
  })

  test("money", () => {
    expect(usd(15.4)).toBe("$15.40")
    expect(usd(210, 0)).toBe("$210")
    expect(usd(1234.5)).toBe("$1,235")
  })

  test("only Claude Code and Codex may use HTTP OAuth", () => {
    expect(httpOauthAllowed("claude_code")).toBe(true)
    expect(httpOauthAllowed("codex")).toBe(true)
    expect(httpOauthAllowed("antigravity")).toBe(false)
    expect(httpOauthAllowed("muse")).toBe(false)
  })

  test("skip reasons", () => {
    expect(skipReason("BREAKER_OPEN")).toBe("Breaker open")
    expect(skipReason("DAILY_SPEND_CAP")).toBe("Daily cap reached")
  })
})
