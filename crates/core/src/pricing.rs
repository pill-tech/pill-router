//! Reference (API-equivalent) pricing.
//!
//! Subscription traffic is valued at list API prices so the planner can
//! compare demand against calibrated window capacity. Operators can set
//! prices on an API provider in the model's route; when none is set (or every
//! token price is zero) a built-in table of typical list prices per model
//! family is used instead. Built-in prices never override configured ones.

use crate::config::{Pricing, RouterConfig};
use crate::routing::TierTarget;
use crate::usage::UsageRollup;

/// `(input, output)` USD per 1M tokens.
const fn table(input: f64, output: f64) -> (f64, f64) {
    (input, output)
}

/// Typical list prices per model family. Matched in order on the lowercased
/// model id; the last row is the generic fallback.
fn builtin_rates(model: &str) -> (f64, f64) {
    let m = model.to_ascii_lowercase();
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
    let (input, output) = builtin_rates(model);
    Pricing {
        input_per_mtok: input,
        output_per_mtok: output,
        cache_read_per_mtok: input * 0.1,
        cache_write_per_mtok: input * 1.25,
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
        assert!((opus.cache_read_per_mtok - opus.input_per_mtok * 0.1).abs() < 1e-12);
        assert_eq!(builtin_reference_pricing("gpt-6.1-terra").per_image, 0.0);
        assert!(builtin_reference_pricing("gemini-nano-banana-3").per_image > 0.0);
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
        // 1M in at $5 + 1M out at $25.
        assert!((rollup_value_usd(&r) - 30.0).abs() < 1e-9);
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
