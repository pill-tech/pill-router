//! Reference (API-equivalent) pricing.
//!
//! Subscription traffic is valued at list API prices so the planner can
//! compare demand against calibrated window capacity. Operators can set
//! prices on an API provider in the model's route; when none is set (or every
//! token price is zero) a built-in table of typical list prices per model
//! family is used instead. Built-in prices never override configured ones.

use crate::config::{Pricing, RouterConfig};
use crate::provider::grok_release;
use crate::routing::TierTarget;
use crate::usage::UsageRollup;

/// `(input, output)` USD per 1M tokens.
const fn table(input: f64, output: f64) -> (f64, f64) {
    (input, output)
}

/// `(major, minor)` version written right after `family` in a Claude model
/// id (`claude-opus-5-6`, `claude-sonnet-5.6`, `us.anthropic.claude-opus-5-6`,
/// `claude-sonnet-5-20261001`). Only one- or two-digit parts count, so a
/// date is never read as a version.
fn claude_version(model: &str, family: &str) -> Option<(u64, Option<u64>)> {
    let short = |t: &str| -> Option<u64> {
        if (1..=2).contains(&t.len()) && t.bytes().all(|c| c.is_ascii_digit()) {
            t.parse().ok()
        } else {
            None
        }
    };
    let mut tokens = model.split(|c: char| !c.is_ascii_alphanumeric());
    tokens.find(|t| *t == family)?;
    let major = short(tokens.next()?)?;
    Some((major, tokens.next().and_then(short)))
}

/// List prices of versioned Claude models whose price differs from their
/// family's: `(input, output, cache read share)`, the share being the
/// fraction of the input price a cache read costs where it is not the usual
/// 10% (cache writes stay at 125% of input).
type VersionedRate = (f64, f64, Option<f64>);

fn versioned_claude_rates(m: &str) -> Option<VersionedRate> {
    let v = |family| claude_version(m, family);
    if let Some(ver) = v("opus") {
        return match ver {
            (5, Some(5 | 6)) => Some((4.0, 20.0, Some(0.05))),
            _ => None,
        };
    }
    if let Some(ver) = v("sonnet") {
        return match ver {
            (5, Some(5 | 6)) => Some((2.0, 10.0, Some(0.05))),
            (5, None) => Some((2.0, 10.0, None)),
            _ => None,
        };
    }
    if let Some(ver) = v("haiku") {
        return match ver {
            (5, Some(5)) => Some((0.10, 0.50, None)),
            _ => None,
        };
    }
    if let Some(ver) = v("fable") {
        return match ver {
            (5, Some(2)) => Some((8.0, 40.0, Some(0.025))),
            (5, Some(1)) => Some((10.0, 50.0, Some(0.025))),
            (5, None) => Some((10.0, 50.0, None)),
            _ => None,
        };
    }
    None
}

/// Typical list prices per model family. Versioned Claude rows come first;
/// then families are matched in order on the lowercased model id; the last
/// row is the generic fallback.
fn builtin_rates(model: &str) -> (f64, f64) {
    let m = model.to_ascii_lowercase();
    if let Some((input, output, _)) = versioned_claude_rates(&m) {
        return table(input, output);
    }
    let has = |s: &str| m.contains(s);
    if has("fable") {
        table(15.0, 75.0)
    } else if has("opus") {
        table(5.0, 25.0)
    } else if has("sonnet") {
        table(3.0, 15.0)
    } else if has("haiku") {
        table(1.0, 5.0)
    } else if has("gemini") || has("neon") || has("carbon") || has("argon") {
        if has("flash") || has("lite") {
            table(0.3, 2.5)
        } else {
            table(2.0, 12.0)
        }
    } else if has("gpt")
        || has("codex")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        table(1.25, 10.0)
    } else {
        table(3.0, 15.0)
    }
}

/// xAI's list prices for a Grok model: `(input, cached input, output)` USD
/// per 1M tokens, without its beta discount or its higher long-context
/// prices. A Grok id of no known price takes the flagship's. `None` for
/// other models.
fn grok_rates(model: &str) -> Option<(f64, f64, f64)> {
    let release = grok_release(model)?;
    Some(match release.as_str() {
        "grok-5-beta" => (2.0, 0.20, 6.0),
        "grok-4.5" => (2.0, 0.30, 6.0),
        // Every 4.20 variant (reasoning, non-reasoning, multi-agent, beta).
        m if m == "grok-4.3" || m == "grok-4.20" || m.starts_with("grok-4.20-") => {
            (1.25, 0.20, 2.50)
        }
        // `grok-4.7` and `grok-4.6` too.
        _ => (2.0, 0.50, 6.0),
    })
}

/// Typical list price of one generated image, for image models.
fn builtin_per_image(model: &str) -> f64 {
    let m = model.to_ascii_lowercase();
    if m.contains("image") || m.contains("banana") || m.contains("imagen") {
        0.04
    } else {
        0.0
    }
}

/// Built-in list pricing for `model` (never all-zero).
pub fn builtin_reference_pricing(model: &str) -> Pricing {
    if let Some((input, cached, output)) = grok_rates(model) {
        return Pricing {
            input_per_mtok: input,
            output_per_mtok: output,
            cache_read_per_mtok: cached,
            // xAI lists no cache write price: a write costs plain input.
            cache_write_per_mtok: input,
            per_image: builtin_per_image(model),
        };
    }
    let (input, output) = builtin_rates(model);
    // `Pricing` has one cache write price: the 5-minute one (125% of
    // input), which is what a cache write without a TTL split is billed at.
    let read_share = versioned_claude_rates(&model.to_ascii_lowercase())
        .and_then(|(_, _, share)| share)
        .unwrap_or(0.1);
    let (cache_read, cache_write) = (input * read_share, input * 1.25);
    Pricing {
        input_per_mtok: input,
        output_per_mtok: output,
        cache_read_per_mtok: cache_read,
        cache_write_per_mtok: cache_write,
        per_image: builtin_per_image(model),
    }
}

impl Pricing {
    /// No token prices are set (image-only or unconfigured pricing).
    pub fn is_unpriced(&self) -> bool {
        self.input_per_mtok <= 0.0 && self.output_per_mtok <= 0.0
    }
}

/// Configured pricing when it has token prices; otherwise the built-in
/// prices for `model`, keeping a configured per-image price.
pub fn effective_pricing(configured: Option<Pricing>, model: &str) -> Pricing {
    match configured {
        Some(p) if !p.is_unpriced() => p,
        Some(p) => {
            let mut b = builtin_reference_pricing(model);
            if p.per_image > 0.0 {
                b.per_image = p.per_image;
            }
            b
        }
        None => builtin_reference_pricing(model),
    }
}

/// Pricing configured on the API providers in `model`'s route, in route
/// order: the first with token prices, else the first with a per-image price,
/// else the first provider's (unpriced) pricing. A free tier listed before a
/// priced one does not shadow the priced one.
pub fn configured_reference_pricing(cfg: &RouterConfig, model: &str) -> Option<Pricing> {
    let route = cfg.route(model)?;
    let providers: Vec<&Pricing> = route
        .tiers
        .iter()
        .filter_map(|t| match &t.target {
            TierTarget::ApiProviderPool { providers } => Some(providers),
            _ => None,
        })
        .flatten()
        .filter_map(|p| cfg.api_provider(p))
        .map(|p| &p.pricing)
        .collect();
    providers
        .iter()
        .find(|p| !p.is_unpriced())
        .or_else(|| providers.iter().find(|p| p.per_image > 0.0))
        .or_else(|| providers.first())
        .map(|p| (*p).clone())
}

/// Reference pricing used to value subscription traffic for `model`.
pub fn reference_pricing(cfg: &RouterConfig, model: &str) -> Pricing {
    effective_pricing(configured_reference_pricing(cfg, model), model)
}

/// USD for token counts at `pricing`. Unset cache prices default to 10% (read)
/// and 125% (write) of the input price.
pub fn token_cost_usd(
    pricing: &Pricing,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> f64 {
    let cr = if pricing.cache_read_per_mtok > 0.0 {
        pricing.cache_read_per_mtok
    } else {
        pricing.input_per_mtok * 0.1
    };
    let cw = if pricing.cache_write_per_mtok > 0.0 {
        pricing.cache_write_per_mtok
    } else {
        pricing.input_per_mtok * 1.25
    };
    (input as f64 * pricing.input_per_mtok
        + output as f64 * pricing.output_per_mtok
        + cache_read as f64 * cr
        + cache_write as f64 * cw)
        / 1_000_000.0
}

/// API-equivalent value of a rollup row. Subscription rows (`acct:` targets)
/// recorded without any value but with tokens (older releases, unpriced
/// routes) are valued at built-in prices; API provider rows keep their
/// recorded value, so deliberately free providers stay free.
pub fn rollup_value_usd(r: &UsageRollup) -> f64 {
    if r.api_equiv_usd > 0.0 {
        r.api_equiv_usd
    } else if r.actual_api_usd > 0.0 {
        r.actual_api_usd
    } else if !r.target.starts_with("acct:") {
        0.0
    } else {
        token_cost_usd(
            &builtin_reference_pricing(&r.model),
            r.input_tokens,
            r.output_tokens,
            r.cache_read_tokens,
            r.cache_write_tokens,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_prices_cover_subscription_models_and_unknowns() {
        for m in [
            "claude-opus-5-5",
            "claude-fable-5-2",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "gpt-6.1-terra",
            "gpt-6-luna",
            "codex-mini",
            "o3",
            "gemini-4-neon",
            "gemini-4-flash",
            "totally-unknown-model",
        ] {
            let p = builtin_reference_pricing(m);
            assert!(!p.is_unpriced(), "{m}");
            assert!(p.output_per_mtok > p.input_per_mtok, "{m}");
        }
        let fable = builtin_reference_pricing("claude-fable-5-2");
        let opus = builtin_reference_pricing("claude-opus-5-5");
        assert!(fable.input_per_mtok > opus.input_per_mtok);
        let sonnet = builtin_reference_pricing("claude-sonnet-5-5");
        let flash = builtin_reference_pricing("gemini-4-flash");
        let neon = builtin_reference_pricing("gemini-4-neon");
        assert!(opus.input_per_mtok > sonnet.input_per_mtok);
        assert!(neon.input_per_mtok > flash.input_per_mtok);
        // Opus 5.5 cache reads are 5% of its input price.
        assert!((opus.cache_read_per_mtok - opus.input_per_mtok * 0.05).abs() < 1e-12);
        assert_eq!(builtin_reference_pricing("gpt-6.1-terra").per_image, 0.0);
        assert!(builtin_reference_pricing("gemini-nano-banana-3").per_image > 0.0);
    }

    #[test]
    fn versioned_claude_5_prices_come_before_family_prices() {
        let rates = |m: &str| {
            let p = builtin_reference_pricing(m);
            (p.input_per_mtok, p.output_per_mtok)
        };
        for (m, want) in [
            ("claude-opus-5-6", (4.0, 20.0)),
            ("claude-opus-5-5", (4.0, 20.0)),
            ("anthropic/claude-opus-5.6", (4.0, 20.0)),
            ("us.anthropic.claude-opus-5-6-v1:0", (4.0, 20.0)),
            ("claude-sonnet-5-6", (2.0, 10.0)),
            ("claude-sonnet-5-5", (2.0, 10.0)),
            ("claude-sonnet-5", (2.0, 10.0)),
            ("claude-sonnet-5-20261001", (2.0, 10.0)),
            ("claude-haiku-5-5", (0.10, 0.50)),
            ("claude-fable-5-2", (8.0, 40.0)),
            ("claude-fable-5-1", (10.0, 50.0)),
            ("claude-fable-5", (10.0, 50.0)),
            // Family prices for everything else.
            ("claude-opus-4-8", (5.0, 25.0)),
            ("claude-opus-5", (5.0, 25.0)),
            ("claude-sonnet-4-6", (3.0, 15.0)),
            ("claude-haiku-4-5", (1.0, 5.0)),
            ("claude-fable", (15.0, 75.0)),
        ] {
            let got = rates(m);
            assert!(
                (got.0 - want.0).abs() < 1e-12 && (got.1 - want.1).abs() < 1e-12,
                "{m}: {got:?} != {want:?}"
            );
        }
        // Cache reads: 5% of input on Opus / Sonnet 5.6 and 5.5, 2.5% on
        // Fable 5.2 / 5.1, the usual 10% elsewhere; writes (the 5-minute
        // price) stay at 125% of input.
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        for (m, read, write) in [
            ("claude-opus-5-6", 0.20, 5.0),
            ("claude-opus-5-5", 0.20, 5.0),
            ("claude-sonnet-5-6", 0.10, 2.50),
            ("claude-sonnet-5-5", 0.10, 2.50),
            ("claude-fable-5-2", 0.20, 10.0),
            ("claude-fable-5-1", 0.25, 12.5),
            ("claude-sonnet-5", 0.20, 2.50),
            ("claude-fable-5", 1.0, 12.5),
            ("claude-haiku-5-5", 0.01, 0.125),
            ("claude-opus-4-8", 0.5, 6.25),
        ] {
            let p = builtin_reference_pricing(m);
            assert!(
                close(p.cache_read_per_mtok, read) && close(p.cache_write_per_mtok, write),
                "{m}: {} / {}",
                p.cache_read_per_mtok,
                p.cache_write_per_mtok
            );
        }
    }

    #[test]
    fn grok_models_are_valued_at_xai_list_prices() {
        for (m, input, cached, output) in [
            ("grok-5-beta", 2.0, 0.20, 6.0),
            ("x-ai/grok-5-beta", 2.0, 0.20, 6.0),
            ("grok-4.7", 2.0, 0.50, 6.0),
            ("grok-4.7-latest", 2.0, 0.50, 6.0),
            ("grok-4.6", 2.0, 0.50, 6.0),
            ("grok-4.5", 2.0, 0.30, 6.0),
            ("grok-4.3", 1.25, 0.20, 2.50),
            ("grok-4.3-0415", 1.25, 0.20, 2.50),
            ("grok-4.20", 1.25, 0.20, 2.50),
            ("grok-4.20-0309", 1.25, 0.20, 2.50),
            ("grok-4.20-reasoning", 1.25, 0.20, 2.50),
            ("x-ai/grok-4.20-0309-non-reasoning", 1.25, 0.20, 2.50),
            ("grok-4.20-multi-agent", 1.25, 0.20, 2.50),
            ("grok-4.20-multi-agent-beta-latest", 1.25, 0.20, 2.50),
            // Any other Grok id.
            ("grok-5", 2.0, 0.50, 6.0),
            ("grok-4.2", 2.0, 0.50, 6.0),
            ("grok-4.200", 2.0, 0.50, 6.0),
        ] {
            let p = builtin_reference_pricing(m);
            assert_eq!(
                (
                    p.input_per_mtok,
                    p.cache_read_per_mtok,
                    p.output_per_mtok,
                    p.cache_write_per_mtok
                ),
                (input, cached, output, input),
                "{m}"
            );
            // A cache write is billed as input, not at 125% of it.
            let write = token_cost_usd(&p, 0, 0, 0, 1_000_000);
            assert!((write - input).abs() < 1e-12, "{m}: {write}");
        }
        let set = Pricing {
            input_per_mtok: 1.0,
            output_per_mtok: 3.0,
            ..Default::default()
        };
        assert_eq!(effective_pricing(Some(set.clone()), "grok-5-beta"), set);
    }

    #[test]
    fn configured_prices_win_and_zero_prices_fall_back() {
        let set = Pricing {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            ..Default::default()
        };
        assert_eq!(effective_pricing(Some(set.clone()), "claude-opus-5-5"), set);
        assert_eq!(
            effective_pricing(None, "claude-opus-5-5"),
            builtin_reference_pricing("claude-opus-5-5")
        );
        assert_eq!(
            effective_pricing(Some(Pricing::default()), "gpt-6.1-terra"),
            builtin_reference_pricing("gpt-6.1-terra")
        );
        // An image-only price is kept alongside built-in token prices.
        let image_only = Pricing {
            per_image: 0.25,
            ..Default::default()
        };
        let p = effective_pricing(Some(image_only), "gemini-nano-banana-3");
        assert_eq!(p.per_image, 0.25);
        assert!(!p.is_unpriced());
    }

    #[test]
    fn route_pricing_lookup() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "paid"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            [api_providers.pricing]
            input_per_mtok = 4.0
            output_per_mtok = 20.0

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["paid"] }
            "#,
        )
        .unwrap();
        assert_eq!(
            reference_pricing(&cfg, "claude-opus-5-5").input_per_mtok,
            4.0
        );
        // No route at all: built-in.
        assert_eq!(
            reference_pricing(&cfg, "gemini-4-neon"),
            builtin_reference_pricing("gemini-4-neon")
        );
    }

    #[test]
    fn unvalued_token_rows_are_valued_and_valued_rows_kept() {
        let mut r = UsageRollup {
            model: "claude-opus-5-5".into(),
            target: "acct:a".into(),
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        // 1M in at $4 + 1M out at $20.
        assert!((rollup_value_usd(&r) - 24.0).abs() < 1e-9);
        r.actual_api_usd = 3.0;
        assert_eq!(rollup_value_usd(&r), 3.0);
        r.api_equiv_usd = 7.0;
        assert_eq!(rollup_value_usd(&r), 7.0);
        assert_eq!(rollup_value_usd(&UsageRollup::default()), 0.0);
        // A free API provider's tokens stay free.
        let free = UsageRollup {
            model: "local-model".into(),
            target: "api:local".into(),
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        assert_eq!(rollup_value_usd(&free), 0.0);
    }

    /// An hour's row sums many requests, so the limit on one request's count
    /// does not apply to it.
    #[test]
    fn an_hourly_row_above_the_request_limit_keeps_its_full_value() {
        let n = 3 * crate::usage::MAX_TOKEN_COUNT;
        let r = UsageRollup {
            model: "claude-opus-5-5".into(),
            target: "acct:a".into(),
            input_tokens: n,
            output_tokens: n,
            ..Default::default()
        };
        // 3000M in at $4 + 3000M out at $20.
        let usd = rollup_value_usd(&r);
        assert!((usd - 72_000.0).abs() < 1e-6, "{usd}");
    }

    #[test]
    fn a_free_tier_listed_first_does_not_shadow_a_priced_one() {
        let cfg = RouterConfig::parse(
            r#"
            [[api_providers]]
            id = "free"
            dialect = "openai_chat"
            base_url = "https://free.example.invalid"

            [[api_providers]]
            id = "images"
            dialect = "openai_chat"
            base_url = "https://images.example.invalid"
            [api_providers.pricing]
            per_image = 0.5

            [[api_providers]]
            id = "paid"
            dialect = "openai_chat"
            base_url = "https://paid.example.invalid"
            [api_providers.pricing]
            input_per_mtok = 2.0
            output_per_mtok = 6.0

            [[models]]
            model = "gpt-6.1-terra"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["free", "images"] }
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["paid"] }

            [[models]]
            model = "img-model"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["free", "images"] }

            [[models]]
            model = "free-only"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["free"] }
            "#,
        )
        .unwrap();
        let p = configured_reference_pricing(&cfg, "gpt-6.1-terra").unwrap();
        assert_eq!((p.input_per_mtok, p.output_per_mtok), (2.0, 6.0));
        // No token prices anywhere: the per-image price is the one kept.
        let p = configured_reference_pricing(&cfg, "img-model").unwrap();
        assert_eq!(p.per_image, 0.5);
        // Only an unpriced provider: built-in token prices apply.
        assert_eq!(
            reference_pricing(&cfg, "free-only"),
            builtin_reference_pricing("free-only")
        );
    }
}
