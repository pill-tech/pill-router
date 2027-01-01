import { describe, expect, test } from "vitest"
import { bucketLabel, compareBuckets, errorKind, httpOauthAllowed, scopeName, skipReason, until, usd } from "../lib/format"

describe("format", () => {
  test("error kinds read in plain words, session limit apart from quota", () => {
    expect(errorKind("session_limit")).toBe("Session limit")
    expect(errorKind("quota_exhausted")).toBe("Out of quota")
    expect(errorKind("all_targets_failed")).toBe("All targets failed")
    expect(errorKind("some_new_kind")).toBe("Some new kind")
  })

  test("bucket labels read in plain words", () => {
    expect(bucketLabel("five_hour")).toBe("5 hour")
    expect(bucketLabel("seven_day")).toBe("Weekly")
    expect(bucketLabel("seven_day", "muse")).toBe("Allowance")
    expect(bucketLabel("seven_day", "grok")).toBe("Weekly")
    expect(bucketLabel("spend_cap", "grok")).toBe("Monthly")
    expect(bucketLabel("spend_cap", "codex")).toBe("Spend cap")
    expect(bucketLabel("scoped_weekly:fable")).toBe("Fable weekly")
    expect(bucketLabel("family_seven_day:gemini_argon")).toBe("Gemini Argon weekly")
    expect(bucketLabel("family_seven_day:gemini")).toBe("Gemini weekly")
    expect(bucketLabel("family_seven_day:claude_gpt")).toBe("Third-party models weekly")
    expect(bucketLabel("family_five_hour:claude_gpt")).toBe("Third-party models 5h")
    expect(bucketLabel("family_seven_day:imagen_pro")).toBe("Imagen pro weekly")
    expect(bucketLabel("scoped_weekly:omelette")).toBe("Opus weekly")
    expect(bucketLabel("scoped_weekly:Omelette")).toBe("Opus weekly")
    expect(bucketLabel("scoped_weekly:Fable")).toBe("Fable weekly")
  })

  test("scope names read as model families, in any casing", () => {
    expect(scopeName("omelette")).toBe("Opus")
    expect(scopeName("Omelette")).toBe("Opus")
    expect(scopeName("Fable")).toBe("Fable")
    expect(scopeName("fable")).toBe("Fable")
    expect(scopeName("Claude_GPT")).toBe("Third-party models")
    expect(scopeName("omelette_4.6")).toBe("Opus 4.6")
    expect(scopeName("imagen_pro")).toBe("Imagen pro")
    expect(scopeName("constructor")).toBe("Constructor")
  })

  test("bucket order keeps each family's 5h and weekly windows together", () => {
    const keys = [
      "spend_cap",
      "family_seven_day:gemini",
      "family_seven_day:imagen",
      "family_five_hour:gemini",
      "family_seven_day:claude_gpt",
      "family_five_hour:imagen",
      "family_five_hour:claude_gpt",
      "family_five_hour:gemini_argon",
      "seven_day",
      "five_hour",
    ]
    const want = [
      "five_hour",
      "seven_day",
      "family_five_hour:claude_gpt",
      "family_seven_day:claude_gpt",
      "family_five_hour:gemini_argon",
      "family_five_hour:gemini",
      "family_seven_day:gemini",
      "family_five_hour:imagen",
      "family_seven_day:imagen",
      "spend_cap",
    ]
    expect([...keys].sort(compareBuckets)).toEqual(want)
    expect([...keys].reverse().sort(compareBuckets)).toEqual(want)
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

  test("only Claude Code, Codex and Grok may use HTTP OAuth", () => {
    expect(httpOauthAllowed("claude_code")).toBe(true)
    expect(httpOauthAllowed("codex")).toBe(true)
    expect(httpOauthAllowed("antigravity")).toBe(false)
    expect(httpOauthAllowed("muse")).toBe(false)
    expect(httpOauthAllowed("grok")).toBe(true)
  })

  test("skip reasons", () => {
    expect(skipReason("BREAKER_OPEN")).toBe("Breaker open")
    expect(skipReason("DAILY_SPEND_CAP")).toBe("Daily cap reached")
  })

  test("a plan refusal reads in plain English, with or without its detail", () => {
    expect(skipReason("MODEL_UNSUPPORTED")).toBe("Model not on this plan")
    expect(skipReason("MODEL_UNSUPPORTED:plan does not include this model (model_not_in_accessible_catalog)")).toBe(
      "Model not on this plan"
    )
  })

  test("locks, exhausted and ineligible quotas read in plain English", () => {
    expect(skipReason("LOCKED:Hard")).toBe("Out of quota")
    expect(skipReason("LOCKED:Hard:unified rate limit rejected")).toBe("Out of quota")
    const raw = skipReason('LOCKED:Hard:{"type":"error","error":{"type":"rate_limit_error"}}')
    expect(raw).toBe("Out of quota")
    expect(raw).not.toMatch(/[{}"]|rate.limit/)
    expect(skipReason("LOCKED:Transient")).toBe("Cooling down")
    expect(skipReason("LOCKED:Transient:529")).toBe("Cooling down")
    expect(skipReason("EXHAUSTED")).toBe("Out of quota")
    expect(skipReason("EXHAUSTED:five_hour")).toBe("Out of quota (5 hour)")
    expect(skipReason("EXHAUSTED:scoped_weekly:fable")).toBe("Out of quota (Fable weekly)")
    expect(skipReason("EXHAUSTED:scoped_weekly:omelette")).toBe("Out of quota (Opus weekly)")
    expect(skipReason("INELIGIBLE")).toBe("Not eligible")
    expect(skipReason("INELIGIBLE:seven_day")).toBe("Not eligible (Weekly)")
    expect(skipReason("INELIGIBLE:family_seven_day:gemini")).toBe("Not eligible (Gemini weekly)")
    expect(skipReason("UNKNOWN")).toBe("Not configured")
    expect(skipReason("target no longer in route")).toBe("Target no longer in route")
    expect(skipReason("NEEDS_SIGNIN")).toBe("Needs sign-in")
  })

  test("a quota family the account lacks reads as its family name", () => {
    expect(skipReason("INELIGIBLE:claude_gpt")).toBe("Not eligible (Third-party models)")
    expect(skipReason("INELIGIBLE:gemini")).toBe("Not eligible (Gemini)")
    expect(skipReason("INELIGIBLE:gemini_argon")).toBe("Not eligible (Gemini)")
  })
})
