//! Upstream credit errors (HTTP 402, and 400s that name credit) rotate keys,
//! fail over, and never reach the client as a raw 402. A reservation
//! shortfall (credit left, just not enough for this request) installs no
//! lock and no breaker; an empty balance opens a bounded breaker for that
//! upstream model only, which recovers through a single half-open probe.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use chrono::{Duration, Utc};
use common::*;
use parking_lot::Mutex;
use pill_router_core::ManualClock;
use pill_router_proxy::{BreakerState, CreditWarningKind};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

const USDC_RESERVATION: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431 (input bound 1048576, output bound 65536 tokens)";
const USDC_EMPTY: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 0 (input bound 1048576, output bound 65536 tokens)";

#[derive(Clone)]
enum Rule {
    Ok,
    /// 402 reservation shortfall when `max_tokens` is above the limit.
    ReserveAbove(u64),
    /// 402 with an empty balance, with an optional `Retry-After`.
    Empty(Option<u64>),
    /// Any status with a JSON body.
    Status(u16, Value),
    /// A 200 stream whose first event is this Anthropic error object.
    StreamError(Value),
    /// OpenRouter-style 402 naming the tokens it affords, when `max_tokens`
    /// is above the limit.
    AffordAbove(u64, u64),
    /// 402 reservation shortfall whatever the request asks for.
    AlwaysShort,
}

/// An upstream answering per upstream model, recording `(model, key)` hits.
#[derive(Clone, Default)]
struct Upstream {
    rules: Arc<Mutex<HashMap<String, Rule>>>,
    /// Rules for one key of a model, ahead of the model's rule.
    key_rules: Arc<Mutex<HashMap<(String, String), Rule>>>,
    hits: Arc<Mutex<Vec<(String, String)>>>,
    /// `(key, body)` of every request.
    sent: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Upstream {
    fn set(&self, model: &str, rule: Rule) {
        self.rules.lock().insert(model.to_string(), rule);
    }

    fn set_for_key(&self, model: &str, key: &str, rule: Rule) {
        self.key_rules
            .lock()
            .insert((model.to_string(), key.to_string()), rule);
    }

    fn hits(&self, model: &str) -> usize {
        self.hits.lock().iter().filter(|(m, _)| m == model).count()
    }

    /// `max_tokens` of each request `key` sent, in order.
    fn caps(&self, key: &str) -> Vec<u64> {
        self.sent
            .lock()
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, b)| b["max_tokens"].as_u64().unwrap_or(0))
            .collect()
    }

    /// The body of each request `key` sent, in order.
    fn bodies(&self, key: &str) -> Vec<Value> {
        self.sent
            .lock()
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, b)| b.clone())
            .collect()
    }

    fn keys(&self, model: &str) -> Vec<String> {
        self.hits
            .lock()
            .iter()
            .filter(|(m, _)| m == model)
            .map(|(_, k)| k.clone())
            .collect()
    }

    async fn spawn(&self) -> String {
        let chat = {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move { up.answer(&h, &b, false) }
            })
        };
        let images = {
            let up = self.clone();
            post(move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move { up.answer(&h, &b, true) }
            })
        };
        spawn(
            Router::new()
                .route("/v1/messages", chat)
                .route("/images/generations", images),
        )
        .await
    }

    fn answer(&self, h: &HeaderMap, body: &Bytes, image: bool) -> axum::response::Response {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let model = v["model"].as_str().unwrap_or_default().to_string();
        let key = h
            .get("x-api-key")
            .or_else(|| h.get("authorization"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .trim_start_matches("Bearer ")
            .to_string();
        self.hits.lock().push((model.clone(), key.clone()));
        self.sent.lock().push((key.clone(), v.clone()));
        let keyed = self.key_rules.lock().get(&(model.clone(), key)).cloned();
        let rule = keyed
            .or_else(|| self.rules.lock().get(&model).cloned())
            .unwrap_or(Rule::Ok);
        let max_tokens = v["max_tokens"].as_u64().unwrap_or(0);
        match rule {
            Rule::ReserveAbove(limit) if max_tokens > limit => json_resp(
                402,
                json!({"error": {"type": "insufficient_credit", "message": USDC_RESERVATION}}),
            ),
            Rule::Empty(retry) => {
                let mut r = json_resp(
                    402,
                    json!({"error": {"type": "insufficient_credit", "message": USDC_EMPTY}}),
                );
                if let Some(s) = retry {
                    r.headers_mut()
                        .insert("retry-after", s.to_string().parse().unwrap());
                }
                r
            }
            Rule::AffordAbove(limit, afford) if max_tokens > limit => json_resp(
                402,
                json!({"error": {"code": 402, "message": format!(
                    "This request requires more credits, or fewer max_tokens. You requested up to {max_tokens} tokens, but can only afford {afford}."
                )}}),
            ),
            Rule::AlwaysShort => json_resp(
                402,
                json!({"error": {"type": "insufficient_credit", "message": USDC_RESERVATION}}),
            ),
            Rule::Status(code, body) => json_resp(code, body),
            Rule::StreamError(error) => sse(format!(
                "event: error\ndata: {}\n\n",
                json!({"type": "error", "error": error})
            )),
            _ if image => json_resp(200, json!({"created": 0, "data": [{"b64_json": "aGk="}]})),
            _ => sse(anthropic_text_sse(&format!("from {model}"))),
        }
    }
}

/// `primary` (two keys) then `backup` (one key) serve `big`; `primary` alone
/// serves `sibling`.
fn config(primary: &str, backup: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "primary"
        dialect = "anthropic_messages"
        base_url = "{primary}"
        priority = 0
        [[api_providers]]
        id = "backup"
        dialect = "anthropic_messages"
        base_url = "{backup}"
        priority = 1
        [[models]]
        model = "big"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["primary", "backup"] }}
        [[models]]
        model = "sibling"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["primary"] }}
        "#
    )
}

struct Setup {
    h: Harness,
    clock: ManualClock,
    primary: Upstream,
    backup: Upstream,
}

async fn setup() -> Setup {
    let (primary, backup) = (Upstream::default(), Upstream::default());
    let (lu, bu) = (primary.spawn().await, backup.spawn().await);
    let clock = ManualClock::new(Utc::now());
    let h = Harness::with(
        &config(&lu, &bu),
        HarnessOpts {
            clock: Some(Arc::new(clock.clone())),
            ..Default::default()
        },
    );
    h.add_key("primary", "primary-key-1");
    h.add_key("primary", "primary-key-2");
    h.add_key("backup", "backup-key-1");
    Setup {
        h,
        clock,
        primary,
        backup,
    }
}

fn chat(model: &str, max_tokens: u64) -> Value {
    json!({"model": model, "max_tokens": max_tokens, "stream": true,
           "messages": [{"role": "user", "content": "hi"}]})
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn reservation_shortfall_fails_over_without_locking_anything() {
    let s = setup().await;
    s.primary.set("big", Rule::ReserveAbove(1000));
    s.backup.set("big", Rule::ReserveAbove(1000));

    let (st, hdrs, body) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_ne!(st, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(header(&hdrs, "x-pill-router-upstream-status"), Some("402"));
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_reservation")
    );
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "overloaded_error", "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream provider"),
        "{v}"
    );
    // Every key of the provider was tried, then the backup.
    let mut keys = s.primary.keys("big");
    keys.sort();
    assert_eq!(keys, vec!["primary-key-1", "primary-key-2"]);
    assert_eq!(s.backup.hits("big"), 1);

    // The sibling model on the same provider serves at once ...
    let (st, _, body) = s.h.post("/v1/messages", chat("sibling", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    // ... and so does a smaller request on the same model, from `primary`.
    let before = s.primary.hits("big");
    let (st, _, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("from big"));
    assert_eq!(s.primary.hits("big"), before + 1);
    assert_eq!(s.backup.hits("big"), 1);

    // No breaker, no lock; a visible low-credit warning, still available.
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Closed
    );
    let now = s.h.router.now();
    assert!(s.h.router.locks().get("api:primary", now).is_none());
    assert!(s.h.router.locks().get("api:primary:big", now).is_none());
    let cfg = s.h.state.config.current();
    let primary =
        s.h.state
            .pool
            .status(&cfg)
            .into_iter()
            .find(|p| p.id == "primary")
            .unwrap();
    assert!(primary.available);
    let w = primary.credit_warning.expect("low-credit warning");
    assert_eq!(w.kind, CreditWarningKind::LowCredit);
    assert_eq!(w.model, "big");
    assert_eq!(w.upstream_status, Some(402));
    // The rejection is recorded per key with its own kind.
    let errors = s.h.db.recent_errors(20).unwrap();
    assert!(
        errors
            .iter()
            .filter(|e| e.kind == "credit_reservation" && e.status == Some(402))
            .count()
            >= 3,
        "{errors:?}"
    );
}

#[tokio::test]
async fn exhaustion_opens_a_bounded_per_model_breaker_that_recovers() {
    let s = setup().await;
    // Upstream asks for a day; the router caps the cooldown at 5 minutes.
    s.primary.set("big", Rule::Empty(Some(86_400)));
    s.backup.set("big", Rule::Empty(None));

    let (st, hdrs, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(header(&hdrs, "x-pill-router-upstream-status"), Some("402"));
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_exhausted")
    );
    let retry: i64 = header(&hdrs, "retry-after").unwrap().parse().unwrap();
    assert!((5..=300).contains(&retry), "{retry}");
    assert_eq!(header(&hdrs, "x-should-retry"), None);
    assert_eq!(s.primary.hits("big"), 2, "both keys tried");
    assert_eq!(s.backup.hits("big"), 1);

    // Per-model only: the sibling on the same provider serves at once.
    let (st, _, body) = s.h.post("/v1/messages", chat("sibling", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Open
    );
    assert!(
        s.h.router
            .locks()
            .get("api:primary", s.h.router.now())
            .is_none()
    );

    // The breaker is bounded at 300s despite `Retry-After: 86400`.
    let cfg = s.h.state.config.current();
    let health = s.h.state.pool.status(&cfg);
    let primary = health.iter().find(|p| p.id == "primary").unwrap();
    let mb = primary
        .model_breakers
        .iter()
        .find(|b| b.model == "big")
        .unwrap();
    let left = mb.open_until.unwrap() - s.h.router.now();
    assert!(
        left <= Duration::seconds(300) && left > Duration::zero(),
        "{left}"
    );
    assert_eq!(
        primary.credit_warning.as_ref().map(|w| w.kind),
        Some(CreditWarningKind::Exhausted)
    );

    // While open, `big` is refused without reaching either upstream, still
    // as an upstream credit problem, never a 402.
    let (st, hdrs, _) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_exhausted")
    );
    assert_eq!((s.primary.hits("big"), s.backup.hits("big")), (2, 1));

    // Past the cooldown, one half-open probe goes through and recovers.
    s.primary.set("big", Rule::Ok);
    s.clock.advance(Duration::seconds(301));
    let (st, _, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s.primary.hits("big"), 3, "a single probe");
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Closed
    );
    assert!(s.h.state.pool.credit_warning("primary").is_none());
}

#[tokio::test]
async fn a_credit_400_is_credit_but_a_validation_400_still_answers_the_client() {
    let up = Upstream::default();
    let url = spawn(Router::new().route(
        "/v1/messages",
        post({
            let up = up.clone();
            move |h: HeaderMap, b: Bytes| {
                let up = up.clone();
                async move {
                    let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                    up.hits.lock().push((
                        v["model"].as_str().unwrap_or_default().to_string(),
                        h.get("x-api-key")
                            .and_then(|k| k.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                    ));
                    if v["model"] == "big" {
                        json_resp(
                            400,
                            json!({"type": "error", "error": {"type": "invalid_request_error",
                                "message": "Your credit balance is too low to access the API."}}),
                        )
                    } else {
                        json_resp(
                            400,
                            json!({"type": "error", "error": {"type": "invalid_request_error",
                                "message": "messages: field required"}}),
                        )
                    }
                }
            }
        }),
    ))
    .await;
    let backup = Upstream::default();
    let bu = backup.spawn().await;
    let h = Harness::new(&config(&url, &bu));
    h.add_key("primary", "k1");
    h.add_key("primary", "k2");

    // Credit 400: both keys, then the backup serves.
    let (st, _, body) = h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(up.hits("big"), 2);
    assert_eq!(backup.hits("big"), 1);
    assert_eq!(
        h.state.pool.credit_warning("primary").map(|w| w.kind),
        Some(CreditWarningKind::Exhausted)
    );

    // A plain validation 400 is relayed as before, without failover.
    let (st, _, _) = h.post("/v1/messages", chat("sibling", 8)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(up.hits("sibling"), 1);
}

fn images_config(a: &str, b: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "pa"
        dialect = "openai_chat"
        base_url = "{a}"
        priority = 0
        [[api_providers]]
        id = "pb"
        dialect = "openai_chat"
        base_url = "{b}"
        priority = 1
        [[models]]
        model = "pix"
        image_generation = true
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["pa", "pb"] }}
        "#
    )
}

#[tokio::test]
async fn image_credit_errors_rotate_keys_fail_over_and_never_leak_402() {
    let (a, b) = (Upstream::default(), Upstream::default());
    let (au, bu) = (a.spawn().await, b.spawn().await);
    let h = Harness::new(&images_config(&au, &bu));
    h.add_key("pa", "pa-1");
    h.add_key("pa", "pa-2");
    h.add_key("pb", "pb-1");
    a.set("pix", Rule::Empty(None));

    // The backup serves once both keys of `pa` ran out of credit.
    let req = json!({"model": "pix", "prompt": "a lighthouse"});
    let (st, _, body) = h.post("/v1/images/generations", req.clone()).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let mut keys = a.keys("pix");
    keys.sort();
    assert_eq!(keys, vec!["pa-1", "pa-2"]);
    assert_eq!(b.hits("pix"), 1);
    assert_eq!(h.state.pool.breaker_state("pa", "pix"), BreakerState::Open);

    // With every target out of credit: a 503, never the upstream's 402.
    b.set("pix", Rule::Empty(Some(30)));
    let (st, hdrs, body) = h.post("/v1/images/generations", req).await;
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(header(&hdrs, "x-pill-router-upstream-status"), Some("402"));
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_exhausted")
    );
    let retry: i64 = header(&hdrs, "retry-after").unwrap().parse().unwrap();
    assert!((5..=300).contains(&retry), "{retry}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "overloaded_error", "{v}");
}

/// The images out-of-credit `503` names no provider either: its last error
/// reads "a provider is out of credit", with the provider's id, name and
/// upstream org id cut from the upstream's own words, status and headers
/// as before; each attempt's error-log row keeps the upstream text whole.
#[tokio::test]
async fn the_image_credit_503_names_no_provider() {
    const PROVIDERS: [&str; 2] = ["pixel-east", "pixel-west"];
    const NAME: &str = "Acme Pixel Relay";
    const ORG: &str = "org-AbCdEf0123456789XyZ01234";
    let (a, b) = (Upstream::default(), Upstream::default());
    let (au, bu) = (a.spawn().await, b.spawn().await);
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "{}"
        name = "{NAME}"
        dialect = "openai_chat"
        base_url = "{au}"
        priority = 0
        [[api_providers]]
        id = "{}"
        name = "{NAME}"
        dialect = "openai_chat"
        base_url = "{bu}"
        priority = 1
        [[models]]
        model = "pix"
        image_generation = true
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["{}", "{}"] }}
        "#,
        PROVIDERS[0], PROVIDERS[1], PROVIDERS[0], PROVIDERS[1]
    ));
    h.add_key(PROVIDERS[0], "east-key-1");
    h.add_key(PROVIDERS[1], "west-key-1");
    let upstream_text = |id: &str| format!("{USDC_EMPTY} ({NAME} {id}, {ORG})");
    for (up, id) in [(&a, PROVIDERS[0]), (&b, PROVIDERS[1])] {
        up.set(
            "pix",
            Rule::Status(
                402,
                json!({"error": {"type": "insufficient_credit", "message": upstream_text(id)}}),
            ),
        );
    }

    let req = json!({"model": "pix", "prompt": "a lighthouse"});
    let (st, hdrs, body) = h.post("/v1/images/generations", req).await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(header(&hdrs, "x-pill-router-upstream-status"), Some("402"));
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_exhausted")
    );
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["error"]["type"], "overloaded_error", "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(
        msg.ends_with(&format!(
            "Last error: a provider is out of credit: {USDC_EMPTY} ([redacted] [redacted], \
             [redacted])"
        )),
        "{msg}"
    );
    for private in [PROVIDERS[0], PROVIDERS[1], NAME, ORG, "127.0.0.1", "api:"] {
        assert!(!text.contains(private), "leaked `{private}`: {text}");
    }
    let rows = h.db.recent_errors(100).unwrap();
    for id in PROVIDERS {
        assert!(
            rows.iter()
                .any(|r| r.kind == "image_generation" && r.message.contains(&upstream_text(id))),
            "{id}: {rows:?}"
        );
    }
}

fn credit_warning_kind(s: &Setup, model: &str) -> Option<CreditWarningKind> {
    s.h.state
        .pool
        .credit_warnings("primary")
        .into_iter()
        .find(|w| w.model == model)
        .map(|w| w.kind)
}

#[tokio::test]
async fn a_short_key_beside_an_empty_key_is_low_credit_without_a_breaker() {
    let s = setup().await;
    s.primary
        .set_for_key("big", "primary-key-1", Rule::ReserveAbove(1000));
    s.primary
        .set_for_key("big", "primary-key-2", Rule::Empty(None));
    s.backup.set("big", Rule::Ok);

    let (st, _, body) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s.primary.hits("big"), 2);
    assert_eq!(
        credit_warning_kind(&s, "big"),
        Some(CreditWarningKind::LowCredit)
    );
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Closed
    );
}

#[tokio::test]
async fn a_reservation_shortfall_stays_visible_when_the_next_key_fails_otherwise() {
    let s = setup().await;
    s.primary
        .set_for_key("big", "primary-key-1", Rule::ReserveAbove(1000));
    s.primary.set_for_key(
        "big",
        "primary-key-2",
        Rule::Status(
            529,
            json!({"error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ),
    );
    s.backup.set("big", Rule::Ok);

    // Whichever key goes first, the request ends on the backup ...
    let (st, _, body) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    // ... and once key 1's shortfall was seen, it is a visible warning.
    let saw_short_key_first =
        s.primary.keys("big").first().map(String::as_str) == Some("primary-key-1");
    if saw_short_key_first {
        assert_eq!(
            credit_warning_kind(&s, "big"),
            Some(CreditWarningKind::LowCredit)
        );
    }
    // Key 2's overload put a short lock on the model; skip waiting it out.
    s.h.router.locks().clear("api:primary:big");
    let (st, _, _) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        credit_warning_kind(&s, "big"),
        Some(CreditWarningKind::LowCredit),
        "rotation puts key 1 first on one of the two requests"
    );
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Closed
    );
}

/// Validation errors that echo a client-chosen field name or value, as
/// strict upstreams word them.
const ECHOED_400S: [&str; 4] = [
    // A field name the client added.
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"insufficient_balance: Extra inputs are not permitted"}}"#,
    r#"{"error":{"message":"Unrecognized request argument supplied: insufficient_credit","type":"invalid_request_error"}}"#,
    // A value the client chose (Anthropic content-block tag, OpenAI enum).
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content.0: Input tag 'your credit balance is too low' found using 'type' does not match any of the expected tags"}}"#,
    r#"{"error":{"message":"Invalid value: 'out of credits'. Supported values are: 'none', 'auto' and 'required'.","type":"invalid_request_error","param":"tool_choice","code":"invalid_value"}}"#,
];

#[tokio::test]
async fn a_validation_400_that_echoes_a_credit_word_is_relayed_untouched() {
    for raw in ECHOED_400S {
        let s = setup().await;
        let upstream: Value = serde_json::from_str(raw).unwrap();
        let message = upstream["error"]["message"].as_str().unwrap().to_string();
        s.primary.set("big", Rule::Status(400, upstream));
        let mut req = chat("big", 8);
        req["insufficient_balance"] = json!(1);
        let (st, hdrs, body) = s.h.post("/v1/messages", req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{raw}");
        assert!(String::from_utf8_lossy(&body).contains(&message), "{raw}");
        assert_eq!(header(&hdrs, "x-pill-router-error"), None, "{raw}");
        assert_eq!(s.primary.hits("big"), 1, "{raw}: no key rotation");
        assert_eq!(s.backup.hits("big"), 0, "{raw}: no failover");
        assert_eq!(
            s.h.state.pool.breaker_state("primary", "big"),
            BreakerState::Closed,
            "{raw}"
        );
        assert!(
            s.h.state.pool.credit_warnings("primary").is_empty(),
            "{raw}"
        );
        // The sibling model keeps serving.
        let (st, _, _) = s.h.post("/v1/messages", chat("sibling", 8)).await;
        assert_eq!(st, StatusCode::OK, "{raw}");
    }
}

#[tokio::test]
async fn an_in_stream_validation_echo_is_a_client_error_but_a_billing_error_is_credit() {
    // A client-chosen tag echoed inside an in-stream validation error.
    let s = setup().await;
    let echoed = "messages.0.content.0: Input tag 'your credit balance is too low' found using 'type' does not match any of the expected tags";
    s.primary.set(
        "big",
        Rule::StreamError(json!({"type": "invalid_request_error", "message": echoed})),
    );
    let (st, hdrs, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert!(String::from_utf8_lossy(&body).contains("Input tag"));
    assert_eq!(header(&hdrs, "x-pill-router-error"), None);
    assert_eq!(s.primary.hits("big"), 1, "no key rotation");
    assert_eq!(s.backup.hits("big"), 0, "no failover");
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Closed
    );
    assert!(s.h.state.pool.credit_warnings("primary").is_empty());

    // The upstream's own billing error in the stream is a credit error.
    let s = setup().await;
    s.primary.set(
        "big",
        Rule::StreamError(json!({
            "type": "invalid_request_error",
            "message": "Your credit balance is too low to access the API."
        })),
    );
    let (st, _, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s.primary.hits("big"), 2, "both keys tried");
    assert_eq!(s.backup.hits("big"), 1, "then the backup served");
    assert_eq!(
        credit_warning_kind(&s, "big"),
        Some(CreditWarningKind::Exhausted)
    );
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Open
    );
}

#[tokio::test]
async fn a_429_that_names_credit_is_a_credit_error_not_a_rate_limit() {
    let s = setup().await;
    s.primary.set(
        "big",
        Rule::Status(
            429,
            json!({"error": {"type": "rate_limit_error", "message": "Your credit balance is too low"}}),
        ),
    );
    s.backup.set("big", Rule::Ok);
    let (st, _, body) = s.h.post("/v1/messages", chat("big", 8)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s.primary.hits("big"), 2, "both keys tried");
    assert_eq!(
        credit_warning_kind(&s, "big"),
        Some(CreditWarningKind::Exhausted)
    );
    let now = s.h.router.now();
    assert!(
        s.h.router.locks().get("api:primary:big", now).is_none(),
        "no transient lock"
    );
    assert_eq!(
        s.h.state.pool.breaker_state("primary", "big"),
        BreakerState::Open
    );
}

/// The out-of-credit 503's `Last error:` names no provider, whichever
/// target's error it is (a credit one or any other); the error log keeps
/// it whole.
#[tokio::test]
async fn the_503_is_clean_and_lets_clients_retry_after_a_passing_failure() {
    let s = setup().await;
    s.primary.set("big", Rule::ReserveAbove(1000));
    s.backup.set(
        "big",
        Rule::Status(
            503,
            json!({"error": {"message": "No requested model is ready on backup"}}),
        ),
    );

    let (st, hdrs, body) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_reservation")
    );
    assert_eq!(
        header(&hdrs, "x-should-retry"),
        None,
        "the backup's overload may pass"
    );
    let v: Value = serde_json::from_slice(&body).unwrap();
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(!msg.contains("  "), "{msg}");
    assert!(!msg.contains('{'), "no raw JSON envelope: {msg}");
    // Another target's error is the last one: shown, its provider cut.
    assert!(
        msg.ends_with("Last error: No requested model is ready on [redacted]"),
        "{msg}"
    );
    assert_no_provider(&s.h, msg, "No requested model is ready on backup");

    // The warning keeps the upstream's message, not its JSON envelope.
    let w =
        s.h.state
            .pool
            .credit_warnings("primary")
            .into_iter()
            .next()
            .unwrap();
    assert_eq!(w.message, USDC_RESERVATION);

    // With nothing retryable, the client is told not to retry as is.
    s.backup.set("big", Rule::ReserveAbove(1000));
    s.h.router.locks().clear("api:backup:big");
    let (st, hdrs, body) = s.h.post("/v1/messages", chat("big", 65_536)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header(&hdrs, "x-should-retry"), Some("false"));
    let v: Value = serde_json::from_slice(&body).unwrap();
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(!msg.contains("  ") && !msg.contains('{'), "{msg}");
    assert!(
        msg.contains("Last error: a provider lacks credit for this request: "),
        "{msg}"
    );
    assert_no_provider(&s.h, msg, "provider `backup` lacks credit");
}

/// `msg` (a client's) names neither provider, while the newest
/// `all_targets_failed` error-log row keeps `kept` whole.
fn assert_no_provider(h: &Harness, msg: &str, kept: &str) {
    for private in ["primary", "backup", "127.0.0.1", "api:"] {
        assert!(!msg.contains(private), "leaked `{private}`: {msg}");
    }
    let row =
        h.db.recent_errors(100)
            .unwrap()
            .into_iter()
            .find(|r| r.kind == "all_targets_failed")
            .expect("an all_targets_failed row");
    assert!(row.message.contains(kept), "{row:?}");
}

#[tokio::test]
async fn image_credit_is_judged_per_request_not_from_shared_state() {
    let (a, b) = (Upstream::default(), Upstream::default());
    let (au, bu) = (a.spawn().await, b.spawn().await);
    let h = Harness::new(&images_config(&au, &bu));
    h.add_key("pa", "pa-1");
    h.add_key("pb", "pb-1");
    let req = json!({"model": "pix", "prompt": "a lighthouse"});

    // A reservation shortfall leaves a fresh low-credit warning on `pa` ...
    a.set("pix", Rule::ReserveAbove(0));
    b.set("pix", Rule::ReserveAbove(0));
    let mut big = req.clone();
    big["max_tokens"] = json!(10);
    let (st, hdrs, _) = h.post("/v1/images/generations", big).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_reservation")
    );

    // ... which never labels a later request's own overload as credit.
    let busy = json!({"error": {"message": "overloaded"}});
    a.set("pix", Rule::Status(503, busy.clone()));
    b.set("pix", Rule::Status(503, busy));
    let (st, hdrs, _) = h.post("/v1/images/generations", req).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!((a.hits("pix"), b.hits("pix")), (2, 2), "both tried again");
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("all_targets_failed")
    );
    assert_eq!(header(&hdrs, "x-should-retry"), None);
}

/// `primary` (two keys) alone serves the Claude models, under their own ids.
async fn claude_setup() -> (Harness, Upstream) {
    let up = Upstream::default();
    let base = up.spawn().await;
    let mut toml = format!(
        r#"
        [[api_providers]]
        id = "primary"
        dialect = "anthropic_messages"
        base_url = "{base}"
        "#
    );
    for model in ["claude-opus-5-5", "claude-sonnet-4-5"] {
        toml.push_str(&format!(
            r#"
        [[models]]
        model = "{model}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["primary"] }}
        "#
        ));
    }
    let h = Harness::new(&toml);
    h.add_key("primary", "primary-key-1");
    h.add_key("primary", "primary-key-2");
    (h, up)
}

/// A Chat request with no `max_tokens`: translated, so the router picks it.
fn chat_no_cap(model: &str) -> Value {
    json!({"model": model, "stream": true, "messages": [{"role": "user", "content": "hi"}]})
}

const KEYS: [&str; 2] = ["primary-key-1", "primary-key-2"];

#[tokio::test]
async fn a_router_chosen_cap_retries_once_at_the_tokens_credit_affords() {
    let (h, up) = claude_setup().await;
    up.set("claude-opus-5-5", Rule::AffordAbove(12_000, 12_000));

    let (st, _, body) = h
        .post("/v1/chat/completions", chat_no_cap("claude-opus-5-5"))
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("from claude-opus-5-5"));
    // One key: the full default, then once at what credit affords.
    let tried: Vec<Vec<u64>> = KEYS.iter().map(|k| up.caps(k)).collect();
    assert!(
        tried.contains(&vec![32_000, 12_000]) && tried.contains(&vec![]),
        "{tried:?}"
    );

    // At `xhigh`, a smaller retry cap would mostly go on thinking: it asks
    // for `high`.
    let mut req = chat_no_cap("claude-opus-5-5");
    req["reasoning_effort"] = json!("xhigh");
    let (st, _, body) = h.post("/v1/chat/completions", req).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    // Requests in the order sent: the first two were the request above.
    let efforts: Vec<(Value, Value)> = up.sent.lock()[2..]
        .iter()
        .map(|(_, b)| {
            (
                b["max_tokens"].clone(),
                b["output_config"]["effort"].clone(),
            )
        })
        .collect();
    assert_eq!(
        efforts,
        vec![
            (json!(40_192), json!("xhigh")),
            (json!(12_000), json!("high"))
        ]
    );
    // A warning only: no breaker, no lock.
    assert_eq!(
        h.state.pool.credit_warning("primary").map(|w| w.kind),
        Some(CreditWarningKind::LowCredit)
    );
    assert_eq!(
        h.state.pool.breaker_state("primary", "claude-opus-5-5"),
        BreakerState::Closed
    );
    let now = h.router.now();
    assert!(h.router.locks().get("api:primary", now).is_none());
    assert!(
        h.router
            .locks()
            .get("api:primary:claude-opus-5-5", now)
            .is_none()
    );
}

#[tokio::test]
async fn a_shortfall_without_a_count_retries_at_8192_with_the_budget_below_it() {
    let (h, up) = claude_setup().await;
    up.set("claude-sonnet-4-5", Rule::ReserveAbove(10_000));
    let mut req = chat_no_cap("claude-sonnet-4-5");
    req["reasoning_effort"] = json!("xhigh");

    let (st, _, body) = h.post("/v1/chat/completions", req).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let tried: Vec<Vec<Value>> = KEYS.iter().map(|k| up.bodies(k)).collect();
    let used = tried.iter().find(|b| !b.is_empty()).unwrap();
    assert_eq!(used.len(), 2, "{tried:?}");
    let pair = |b: &Value| {
        (
            b["max_tokens"].clone(),
            b["thinking"]["budget_tokens"].clone(),
        )
    };
    assert_eq!(pair(&used[0]), (json!(40_192), json!(32_000)));
    // The budget is halved to the new cap, leaving room for the answer.
    assert_eq!(pair(&used[1]), (json!(8_192), json!(4_096)));
    assert!(
        tried.iter().any(Vec::is_empty),
        "the other key was not needed"
    );
}

#[tokio::test]
async fn a_client_cap_is_never_shrunk() {
    let (h, up) = claude_setup().await;
    up.set("claude-opus-5-5", Rule::ReserveAbove(10_000));
    let mut req = chat_no_cap("claude-opus-5-5");
    req["max_tokens"] = json!(32_000);

    let (st, hdrs, _) = h.post("/v1/chat/completions", req).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_reservation")
    );
    for k in KEYS {
        assert_eq!(up.caps(k), vec![32_000], "{k}");
    }
}

#[tokio::test]
async fn the_next_key_gets_the_full_default_and_each_key_retries_once() {
    // A short key, then a key with credit: the second still gets the full
    // default, not the first key's retry cap.
    let (h, up) = claude_setup().await;
    up.set_for_key("claude-opus-5-5", "primary-key-1", Rule::AlwaysShort);
    for _ in 0..2 {
        let (st, _, body) = h
            .post("/v1/chat/completions", chat_no_cap("claude-opus-5-5"))
            .await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    // Rotation puts the short key first on one of the two requests.
    assert_eq!(up.caps("primary-key-1"), vec![32_000, 8_192]);
    assert_eq!(up.caps("primary-key-2"), vec![32_000, 32_000]);

    // Every key short: each is retried exactly once, then the request fails
    // over (here, to nothing) with the shortfall named.
    let (h, up) = claude_setup().await;
    up.set("claude-opus-5-5", Rule::AlwaysShort);
    let (st, hdrs, _) = h
        .post("/v1/chat/completions", chat_no_cap("claude-opus-5-5"))
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        header(&hdrs, "x-pill-router-error"),
        Some("upstream_credit_reservation")
    );
    for k in KEYS {
        assert_eq!(up.caps(k), vec![32_000, 8_192], "{k}");
    }
    assert_eq!(
        h.state.pool.breaker_state("primary", "claude-opus-5-5"),
        BreakerState::Closed
    );
}
