//! `/v1/images/generations` for Nano Banana 3 (`gemini-nano-banana-3`):
//! OpenRouter-style passthrough, Gemini native `imageConfig`, empty-image
//! failover and subscription-harness failover.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use axum::routing::post;
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::AccountConfig;
use pill_router_core::routing::LockKind;
use pill_router_core::usage::UsageRollup;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ContentPart, CreditWarningKind, ErrorKind, ExecContext,
    ExecError, ImageSource, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODEL: &str = "gemini-nano-banana-3";

/// An OpenAI-style `/images/generations` upstream answering `reply`.
fn images_upstream(rec: Recorder, reply: Value) -> Router {
    Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let (rec, reply) = (rec.clone(), reply.clone());
            async move {
                rec.record(&h, &b);
                json_resp(200, reply)
            }
        }),
    )
}

fn openrouter_cfg(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{base}"
        model_aliases = {{ "{MODEL}" = "google/{MODEL}" }}
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        "#
    )
}

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

#[tokio::test]
async fn openrouter_passthrough_preserves_image_options_and_strips_stream() {
    let rec = Recorder::default();
    let reply =
        json!({"created": 7, "data": [{"b64_json": "iVBORw0K", "media_type": "image/png"}]});
    let base = spawn(images_upstream(rec.clone(), reply.clone())).await;
    let h = Harness::new(&openrouter_cfg(&base));
    h.add_key("openrouter", "sk-or-test-0001");
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({
                "model": MODEL, "prompt": "a lighthouse", "stream": false, "n": 1,
                "background": "transparent", "output_format": "png", "resolution": "2K",
                "aspect_ratio": "16:9", "quality": "high", "seed": 42,
                "input_references": [{"url": "https://example.invalid/ref.png"}],
                "provider": {"order": ["google"]}
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body), reply);
    assert_eq!(rec.count(), 1);
    let sent = rec.last_body();
    assert_eq!(sent["model"], json!(format!("google/{MODEL}")));
    assert!(
        sent.get("stream").is_none(),
        "stream leaked upstream: {sent}"
    );
    assert_eq!(sent["prompt"], "a lighthouse");
    assert_eq!(sent["background"], "transparent");
    assert_eq!(sent["output_format"], "png");
    assert_eq!(sent["resolution"], "2K");
    assert_eq!(sent["aspect_ratio"], "16:9");
    assert_eq!(sent["quality"], "high");
    assert_eq!(sent["seed"], 42);
    assert_eq!(sent["n"], 1);
    assert_eq!(
        sent["input_references"],
        json!([{"type": "image_url", "image_url": {"url": "https://example.invalid/ref.png"}}])
    );
    assert_eq!(sent["provider"], json!({"order": ["google"]}));
    assert_eq!(
        rec.last_headers()["authorization"],
        "Bearer sk-or-test-0001"
    );
}

#[tokio::test]
async fn streaming_image_requests_are_refused_before_any_upstream() {
    let rec = Recorder::default();
    let base = spawn(images_upstream(
        rec.clone(),
        json!({"data": [{"b64_json": "AAAA"}]}),
    ))
    .await;
    let h = Harness::new(&openrouter_cfg(&base));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "x", "stream": true}),
        )
        .await;
    assert_eq!(s, 400);
    assert!(
        String::from_utf8_lossy(&body)
            .contains("streaming is not supported on /v1/images/generations")
    );
    assert_eq!(rec.count(), 0);
}

fn three_provider_cfg(a: &str, b: &str, c: &str) -> String {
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
        [[api_providers]]
        id = "pc"
        dialect = "openai_chat"
        base_url = "{c}"
        priority = 2
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["pa", "pb", "pc"] }}
        "#
    )
}

/// An OpenAI-style `/images/generations` upstream answering `status` and
/// `reply`.
fn images_upstream_status(rec: Recorder, status: u16, reply: Value) -> Router {
    Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let (rec, reply) = (rec.clone(), reply.clone());
            async move {
                rec.record(&h, &b);
                json_resp(status, reply)
            }
        }),
    )
}

/// The `error` object of an error body.
fn error_of(body: &[u8]) -> Value {
    body_json(body)["error"].clone()
}

fn breaker_closed(h: &Harness, provider: &str, model: &str) -> bool {
    h.state.pool.breaker_state(provider, model) == pill_router_proxy::BreakerState::Closed
        && h.state.pool.breaker_open_until(provider, model).is_none()
}

/// Usage rows of `target` this hour: (requests, input tokens, paid USD).
fn usage_of(h: &Harness, target: &str) -> (u64, u64, f64) {
    h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
        .unwrap()
        .iter()
        .filter(|r| r.target == target)
        .fold((0, 0, 0.0), |(n, i, usd), r| {
            (n + r.requests, i + r.input_tokens, usd + r.actual_api_usd)
        })
}

#[tokio::test]
async fn one_empty_provider_fails_over_and_urls_count() {
    let (ra, rb, rc) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let a = spawn(images_upstream(ra.clone(), json!({"data": [{}]}))).await;
    let url_reply = json!({"created": 1, "data": [{"url": "https://example.invalid/a.png"}]});
    let b = spawn(images_upstream(rb.clone(), url_reply.clone())).await;
    let c = spawn(images_upstream(rc.clone(), url_reply.clone())).await;
    let h = Harness::new(&three_provider_cfg(&a, &b, &c));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body), url_reply);
    assert_eq!((ra.count(), rb.count(), rc.count()), (1, 1, 0));
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("api:pa")
            && e.message == "upstream returned no image (empty)"),
        "{errors:?}"
    );
    // An image-less answer is not a provider failure.
    assert!(breaker_closed(&h, "pa", MODEL));
    assert_eq!(usage_of(&h, "api:pa").0, 1);
}

#[tokio::test]
async fn empty_image_items_stop_at_the_no_image_cap() {
    let (ra, rb, rc) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let a = spawn(images_upstream(ra.clone(), json!({"data": [{}]}))).await;
    let b = spawn(images_upstream(
        rb.clone(),
        json!({"data": [{"b64_json": ""}]}),
    ))
    .await;
    let url_reply = json!({"created": 1, "data": [{"url": "https://example.invalid/a.png"}]});
    let c = spawn(images_upstream(rc.clone(), url_reply)).await;
    let h = Harness::new(&three_provider_cfg(&a, &b, &c));
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(error_of(&body)["code"], "no_image_generated");
    // Two image-less answers end the request: the third is never paid.
    assert_eq!((ra.count(), rb.count(), rc.count()), (1, 1, 0));
    assert!(hd.get("retry-after").is_none());
}

#[tokio::test]
async fn only_empty_images_everywhere_is_no_image_generated() {
    let (ra, rb, rc) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let a = spawn(images_upstream(ra.clone(), json!({"data": [{}]}))).await;
    let b = spawn(images_upstream(
        rb.clone(),
        json!({"data": [{"b64_json": "", "url": ""}]}),
    ))
    .await;
    let c = spawn(images_upstream(rc.clone(), json!({"data": []}))).await;
    // One failure would open a breaker: an image-less answer must not be one.
    let h = Harness::new(&breaker_after_one_failure(&three_provider_cfg(&a, &b, &c)));
    for round in 1..=2 {
        let (s, hd, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "a cat"}),
            )
            .await;
        assert_eq!(s, 422, "{round}: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            error_of(&body),
            json!({
                "message": "upstream returned no image (empty)",
                "type": "invalid_request_error",
                "code": "no_image_generated"
            })
        );
        // Both rounds reach the same two providers: neither was opened.
        assert_eq!((ra.count(), rb.count(), rc.count()), (round, round, 0));
        assert!(hd.get("retry-after").is_none());
        for p in ["pa", "pb", "pc"] {
            assert!(breaker_closed(&h, p, MODEL), "{round}: {p}");
        }
    }
}

/// `cfg` with every API provider's breaker opening on its first failure.
/// Each `[[api_providers]]` block must carry a `priority = N` line (N < 10).
fn breaker_after_one_failure(cfg: &str) -> String {
    let mut out = cfg.to_string();
    for n in 0..10 {
        out = out.replace(
            &format!("priority = {n}\n"),
            &format!("priority = {n}\n[api_providers.breaker]\nfailure_threshold = 1\n"),
        );
    }
    assert!(out.contains("failure_threshold = 1"), "{out}");
    out
}

#[tokio::test]
async fn an_openai_content_policy_400_passes_through_and_stops() {
    let (ra, rb) = (Recorder::default(), Recorder::default());
    let refusal = json!({"error": {
        "message": "Your request was rejected by the safety system.",
        "type": "invalid_request_error",
        "code": "content_policy_violation",
        "param": null
    }});
    let a = spawn(images_upstream_status(ra.clone(), 400, refusal)).await;
    let ok = json!({"created": 1, "data": [{"b64_json": "QQ=="}]});
    let b = spawn(images_upstream(rb.clone(), ok.clone())).await;
    let c = spawn(images_upstream(Recorder::default(), ok)).await;
    let h = Harness::new(&three_provider_cfg(&a, &b, &c));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 400, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        error_of(&body),
        json!({
            "message": "Your request was rejected by the safety system.",
            "type": "invalid_request_error",
            "code": "content_policy_violation"
        })
    );
    assert_eq!((ra.count(), rb.count()), (1, 0));
    assert!(breaker_closed(&h, "pa", MODEL));
}

#[tokio::test]
async fn an_upstream_4xx_message_is_extracted_not_raw_json() {
    let ra = Recorder::default();
    let reply = json!({"error": {"code": 400, "message": "bad aspect ratio",
                                 "status": "INVALID_ARGUMENT"}});
    let a = spawn(images_upstream_status(ra.clone(), 400, reply)).await;
    let rb = Recorder::default();
    let b = spawn(images_upstream(rb.clone(), json!({"data": []}))).await;
    let h = Harness::new(&three_provider_cfg(&a, &b, &b));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 400);
    let e = error_of(&body);
    assert_eq!(e["message"], "bad aspect ratio");
    assert_eq!(e["type"], "invalid_request_error");
    assert_eq!(rb.count(), 0);
}

/// Image types Gemini takes as input.
const GEMINI_INPUT_MIMES: [&str; 6] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/bmp",
    "image/heic",
    "image/heif",
];

/// Why a strict Gemini would refuse this `generateContent` body sent to
/// `path`, if it would:
/// - `candidateCount` above 1 (Nano Banana returns one candidate);
/// - input images of other types, and `fileData` without an `https://` URI or
///   a `mimeType`;
/// - `ThinkingConfig` with anything but a known `thinkingLevel`;
/// - `ImageConfig` fields and enum values Gemini lacks, with sizes per model
///   (Nano Banana 3: no 512; Nano Banana 2.1 and Gemini 3 Pro Image: neither
///   512 nor 8K; others: no 8K);
/// - an `UPSCALE` with text, an `aspectRatio`, no input image, or a small size.
fn gemini_rejects(path: &str, body: &Value) -> Option<String> {
    let generation = &body["generationConfig"];
    if generation
        .get("candidateCount")
        .and_then(Value::as_u64)
        .is_some_and(|c| c > 1)
    {
        return Some("Multiple candidates is not enabled for this model".into());
    }
    let parts = body["contents"][0]["parts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for part in &parts {
        if let Some(d) = part.get("inlineData") {
            let mime = d["mimeType"].as_str().unwrap_or_default();
            if !GEMINI_INPUT_MIMES.contains(&mime) {
                return Some(format!("Unsupported MIME type: {mime}"));
            }
        }
        if let Some(f) = part.get("fileData") {
            let uri = f["fileUri"].as_str().unwrap_or_default();
            if !uri.starts_with("https://") {
                return Some(format!("Unsupported file uri: {uri}"));
            }
            let mime = f["mimeType"].as_str().unwrap_or_default();
            if !GEMINI_INPUT_MIMES.contains(&mime) {
                return Some(format!("Unsupported MIME type: {mime:?}"));
            }
        }
    }
    if let Some(thinking) = generation.get("thinkingConfig") {
        let Some(t) = thinking.as_object() else {
            return Some("thinkingConfig is not an object".into());
        };
        for (k, v) in t {
            if k != "thinkingLevel" {
                return Some(format!(
                    "Unknown name \"{k}\" at 'generation_config.thinking_config'"
                ));
            }
            if !v
                .as_str()
                .is_some_and(|v| ["MINIMAL", "MEDIUM", "HIGH"].contains(&v))
            {
                return Some(format!(
                    "Invalid value at 'generation_config.thinking_config.thinking_level': {v}"
                ));
            }
        }
    }
    let cfg = generation.get("imageConfig")?;
    let Some(cfg) = cfg.as_object() else {
        return Some("imageConfig is not an object".into());
    };
    let upscale = cfg.get("task").and_then(Value::as_str) == Some("UPSCALE");
    let nb3 = path.contains("nano-banana-3");
    let pro = path.contains("nano-banana-2.1") || path.contains("gemini-3-pro-image");
    for (k, v) in cfg {
        let allowed: &[&str] = match k.as_str() {
            "aspectRatio" if upscale => {
                return Some("aspectRatio is not supported for UPSCALE".into());
            }
            "aspectRatio" => &[
                "1:1", "1:4", "4:1", "1:8", "8:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4",
                "9:16", "16:9", "21:9",
            ],
            "imageSize" if upscale => &["2K", "4K", "8K"],
            "imageSize" if nb3 => &["1K", "2K", "4K", "8K"],
            "imageSize" if pro => &["1K", "2K", "4K"],
            "imageSize" => &["512", "1K", "2K", "4K"],
            "background" => &["AUTO", "TRANSPARENT", "OPAQUE"],
            "task" => &["UPSCALE", "SVG_LAYERING"],
            _ => {
                return Some(format!(
                    "Invalid JSON payload received. Unknown name \"{k}\" at \
                     'generation_config.image_config': Cannot find field."
                ));
            }
        };
        if !v.as_str().is_some_and(|v| allowed.contains(&v)) {
            return Some(format!(
                "Invalid value at 'generation_config.image_config.{k}': {v}"
            ));
        }
    }
    if upscale {
        if parts.iter().any(|p| p.get("text").is_some()) {
            return Some("UPSCALE does not accept text input".into());
        }
        let images = parts
            .iter()
            .filter(|p| p.get("inlineData").is_some() || p.get("fileData").is_some())
            .count();
        if images == 0 {
            return Some("UPSCALE needs an input image".into());
        }
    }
    None
}

/// The default strict Gemini answer: text, one SVG, and two empty images.
fn gemini_default_reply() -> Value {
    json!({"candidates": [{"content": {"role": "model", "parts": [
        {"text": "here you go"},
        {"inlineData": {"mimeType": "image/svg+xml", "data": "PHN2Zz4="}},
        {"inlineData": {"mimeType": "image/png", "data": ""}},
        {"inlineData": {"mimeType": "image/png", "data": "  "}}
    ]}}]})
}

/// A Gemini `generateContent` upstream that refuses unknown `imageConfig`
/// keys and enum values with `400 INVALID_ARGUMENT`, as Google does.
fn strict_gemini(rec: Recorder, paths: Arc<Mutex<Vec<String>>>) -> Router {
    strict_gemini_with(rec, paths, gemini_default_reply())
}

/// [`strict_gemini`], answering `reply` to every valid request.
fn strict_gemini_with(rec: Recorder, paths: Arc<Mutex<Vec<String>>>, reply: Value) -> Router {
    Router::new().fallback(post(move |uri: Uri, h: HeaderMap, b: Bytes| {
        let (rec, paths, reply) = (rec.clone(), paths.clone(), reply.clone());
        async move {
            rec.record(&h, &b);
            paths.lock().push(uri.path().to_string());
            let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            if let Some(why) = gemini_rejects(uri.path(), &body) {
                return json_resp(
                    400,
                    json!({"error": {"code": 400, "message": why, "status": "INVALID_ARGUMENT"}}),
                );
            }
            json_resp(200, reply)
        }
    }))
}

fn gemini_cfg(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{base}"
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        "#
    )
}

#[tokio::test]
async fn strict_gemini_mock_refuses_unknown_image_config() {
    // The mock itself must refuse what Google refuses, or the tests below
    // would pass with bad fields.
    let base = spawn(strict_gemini(Recorder::default(), Arc::default())).await;
    let http = reqwest::Client::new();
    for (cfg, ok) in [
        (json!({"aspectRatio": "1:1", "imageSize": "4K"}), true),
        (json!({"aspectRatio": "21:9", "imageSize": "8K"}), true),
        // Nano Banana 3 has no 512.
        (json!({"imageSize": "512"}), false),
        (json!({"aspectRatio": "2:1"}), false),
        (json!({"imageSize": "768"}), false),
        (json!({"imageSize": "1.5K"}), false),
        // UPSCALE with no input image, or with an aspect ratio.
        (json!({"task": "UPSCALE"}), false),
        (json!({"task": "UPSCALE", "aspectRatio": "1:1"}), false),
        (json!({"outputMimeType": "image/png"}), false),
        (json!({"background": "transparent"}), false),
        (json!({"imageSize": "2k"}), false),
        (json!({"task": "INPAINT"}), false),
    ] {
        let r = http
            .post(format!("{base}/v1beta/models/{MODEL}:generateContent"))
            .json(&json!({"generationConfig": {"imageConfig": cfg}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().is_success(), ok, "{cfg}");
    }
    let image = json!({"inlineData": {"mimeType": "image/png", "data": "AAAA"}});
    for (body, ok) in [
        (
            json!({"contents": [{"parts": [image]}],
                   "generationConfig": {"imageConfig": {"task": "UPSCALE", "imageSize": "8K"}}}),
            true,
        ),
        (
            json!({"contents": [{"parts": [image, {"text": "sharper"}]}],
                   "generationConfig": {"imageConfig": {"task": "UPSCALE"}}}),
            false,
        ),
        (
            json!({"contents": [{"parts": [image]}],
                   "generationConfig": {"imageConfig": {"task": "UPSCALE", "imageSize": "1K"}}}),
            false,
        ),
        (
            json!({"generationConfig": {"thinkingConfig": {"thinkingLevel": "HIGH"}}}),
            true,
        ),
        (
            json!({"generationConfig": {"thinkingConfig": {"thinkingLevel": "LOW"}}}),
            false,
        ),
        (
            json!({"generationConfig": {"thinkingConfig": {"includeThoughts": true}}}),
            false,
        ),
        (json!({"generationConfig": {"candidateCount": 1}}), true),
        (json!({"generationConfig": {"candidateCount": 2}}), false),
        (
            json!({"contents": [{"parts": [
                {"fileData": {"mimeType": "image/png", "fileUri": "https://example.invalid/a.png"}}
            ]}]}),
            true,
        ),
        (
            json!({"contents": [{"parts": [
                {"fileData": {"fileUri": "https://example.invalid/a.png"}}
            ]}]}),
            false,
        ),
        (
            json!({"contents": [{"parts": [
                {"fileData": {"mimeType": "image/png", "fileUri": "gs://bucket/a.png"}}
            ]}]}),
            false,
        ),
        (
            json!({"contents": [{"parts": [
                {"inlineData": {"mimeType": "image/gif", "data": "R0lG"}}
            ]}]}),
            false,
        ),
    ] {
        let r = http
            .post(format!("{base}/v1beta/models/{MODEL}:generateContent"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().is_success(), ok, "{body}");
    }
    // Other image models have 512 but no 8K; Nano Banana 2.1 and Gemini 3
    // Pro Image neither.
    for (model, size, ok) in [
        ("gemini-3.1-flash-image-preview", "512", true),
        ("gemini-3.1-flash-image-preview", "4K", true),
        ("gemini-3.1-flash-image-preview", "8K", false),
        ("gemini-nano-banana-2.1", "4K", true),
        ("gemini-nano-banana-2.1", "512", false),
        ("gemini-nano-banana-2.1", "8K", false),
        ("gemini-3-pro-image-preview", "1K", true),
        ("gemini-3-pro-image-preview", "8K", false),
    ] {
        let r = http
            .post(format!("{base}/v1beta/models/{model}:generateContent"))
            .json(&json!({"generationConfig": {"imageConfig": {"imageSize": size}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().is_success(), ok, "{model} {size}");
    }
}

#[tokio::test]
async fn gemini_native_forwards_normalized_image_config_and_returns_media_type() {
    let rec = Recorder::default();
    let paths: Arc<Mutex<Vec<String>>> = Arc::default();
    let base = spawn(strict_gemini(rec.clone(), paths.clone())).await;
    let h = Harness::new(&gemini_cfg(&base));
    h.add_key("gem", "gem-test-key-0001");
    // OpenRouter-style lowercase values, plus `output_format`, which has no
    // Gemini `ImageConfig` field.
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({
                "model": MODEL, "prompt": "layered logo", "aspect_ratio": "1:1",
                "resolution": "4k", "output_format": "svg", "background": "transparent",
                "task": "svg_layering", "stream": false
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    let out = body_json(&body);
    let data = out["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{out}");
    assert_eq!(data[0]["b64_json"], "PHN2Zz4=");
    assert_eq!(data[0]["media_type"], "image/svg+xml");
    assert_eq!(
        paths.lock().last().unwrap(),
        &format!("/v1beta/models/{MODEL}:generateContent")
    );
    let sent = rec.last_body();
    assert_eq!(sent["contents"][0]["parts"][0]["text"], "layered logo");
    assert_eq!(
        sent["generationConfig"]["imageConfig"],
        json!({
            "aspectRatio": "1:1", "imageSize": "4K",
            "background": "TRANSPARENT", "task": "SVG_LAYERING"
        })
    );
    assert_eq!(
        sent["generationConfig"]["responseModalities"],
        json!(["TEXT", "IMAGE"])
    );
}

#[tokio::test]
async fn gemini_native_drops_unknown_image_options() {
    let rec = Recorder::default();
    let base = spawn(strict_gemini(rec.clone(), Arc::default())).await;
    let h = Harness::new(&gemini_cfg(&base));
    h.add_key("gem", "gem-test-key-0001");
    for (req, expect) in [
        // Only unsupported values: no `imageConfig` at all.
        (
            json!({"output_format": "png", "resolution": "1024x1024",
                   "background": "checkerboard", "task": "inpaint"}),
            None,
        ),
        (
            json!({"output_format": "jpeg", "resolution": "2k", "background": "nope"}),
            Some(json!({"imageSize": "2K"})),
        ),
        // Undocumented sizes and ratios, and unknown tasks.
        (
            json!({"resolution": "768", "aspect_ratio": "2:1", "task": "inpaint"}),
            None,
        ),
        (
            json!({"resolution": "1.5K", "aspect_ratio": "9:16", "task": "inpaint"}),
            Some(json!({"aspectRatio": "9:16"})),
        ),
        (json!({"resolution": "2.5k", "aspect_ratio": "16:10"}), None),
        (
            json!({"resolution": "3.5K", "aspect_ratio": "21:9", "task": "svg_layering"}),
            Some(json!({"aspectRatio": "21:9", "task": "SVG_LAYERING"})),
        ),
    ] {
        let mut req = req;
        req["model"] = json!(MODEL);
        req["prompt"] = json!("a cat");
        let (s, _, body) = h.post("/v1/images/generations", req.clone()).await;
        assert_eq!(s, 200, "{req}: {}", String::from_utf8_lossy(&body));
        let sent = rec.last_body();
        assert_eq!(
            sent["generationConfig"].get("imageConfig").cloned(),
            expect,
            "{req}"
        );
    }
}

#[tokio::test]
async fn non_false_stream_values_are_refused() {
    let rec = Recorder::default();
    let base = spawn(images_upstream(
        rec.clone(),
        json!({"data": [{"b64_json": "AAAA"}]}),
    ))
    .await;
    let h = Harness::new(&openrouter_cfg(&base));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "x", "stream": true}),
        )
        .await;
    assert_eq!(s, 400);
    assert!(
        String::from_utf8_lossy(&body)
            .contains("streaming is not supported on /v1/images/generations")
    );
    // Anything but a boolean is a malformed `stream`, not a streaming request.
    for stream in [
        json!("true"),
        json!("false"),
        json!(1),
        json!(0),
        json!([]),
        json!({}),
    ] {
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "x", "stream": stream}),
            )
            .await;
        assert_eq!(s, 400, "{stream}");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("stream must be false"), "{stream}: {text}");
        assert!(
            !text.contains("streaming is not supported"),
            "{stream}: {text}"
        );
    }
    assert_eq!(rec.count(), 0);
    for stream in [Value::Null, json!(false)] {
        let (s, _, _) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "x", "stream": stream}),
            )
            .await;
        assert_eq!(s, 200, "{stream}");
        assert!(rec.last_body().get("stream").is_none());
    }
    assert_eq!(rec.count(), 2);
}

#[tokio::test]
async fn passthrough_returns_only_billed_images() {
    let rec = Recorder::default();
    let base = spawn(images_upstream(
        rec.clone(),
        json!({"created": 3, "usage": {"total_tokens": 9}, "data": [
            {}, {"b64_json": "", "revised_prompt": "x"}, {"url": "  "},
            {"b64_json": "AAAA", "revised_prompt": "a cat"},
            {"url": "https://example.invalid/b.png"}
        ]}),
    ))
    .await;
    let h = Harness::new(&openrouter_cfg(&base));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat", "n": 2}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        body_json(&body),
        json!({"created": 3, "usage": {"total_tokens": 9}, "data": [
            {"b64_json": "AAAA", "revised_prompt": "a cat"},
            {"url": "https://example.invalid/b.png"}
        ]})
    );
}

/// What the mock harness does for the account it is asked to run on.
#[derive(Clone)]
enum Mode {
    /// The harness rejects the model mid-stream (not a limit).
    StreamError,
    /// The harness reports a non-quota failure as an `Err` item.
    StreamTransient,
    /// The harness hits its quota mid-stream.
    StreamQuota,
    /// The harness hits its quota mid-stream, with a reset already past.
    StreamQuotaStale,
    /// The harness's image tool produces this many distinct images.
    Images(usize),
    /// The harness produces this many images, then hits its quota.
    ImagesThenQuota(usize),
    /// The harness refuses to start because of a rate limit.
    StartRateLimited,
    /// The harness refuses to start with a retry time already past.
    StartRateLimitedStale,
    /// The harness's image tool produces an image.
    Image,
    /// The harness produces an image, then hits its quota.
    ImageThenQuota,
    /// The harness answers in text only.
    TextOnly,
    /// The account is at its concurrent session limit (busy, not failing).
    StartBusy,
    /// The harness refuses the prompt for policy (text, then `refusal`).
    Refusal,
    /// The harness turn is aborted (`cancelled`) before any image.
    Cancelled,
}

/// `count` distinct PNG images: `img-0`, `img-1`, ... as data.
fn numbered_images(count: usize) -> impl Iterator<Item = StreamEvent> {
    (0..count).map(|i| StreamEvent::ImageOutput {
        media_type: "image/png".into(),
        data: format!("img-{i}"),
    })
}

struct MockHarness {
    mode: Mode,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for MockHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let text = req
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<String>();
        self.prompts.lock().push(text);
        let start = Ok(StreamEvent::MessageStart {
            id: None,
            model: Some(req.model.clone()),
        });
        let evs: Vec<Result<StreamEvent, ExecError>> = match self.mode {
            Mode::StreamError => vec![
                start,
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "-32602: unsupported model gemini-nano-banana-3".into(),
                }),
            ],
            Mode::StreamTransient => vec![
                start,
                Err(ExecError::Transient("harness exited unexpectedly".into())),
            ],
            Mode::StreamQuota => vec![
                start,
                Err(ExecError::QuotaExhausted {
                    reset_at: Some(chrono::Utc::now() + chrono::Duration::hours(3)),
                }),
            ],
            Mode::StreamQuotaStale => vec![
                start,
                Err(ExecError::QuotaExhausted {
                    reset_at: Some(chrono::Utc::now() - chrono::Duration::minutes(5)),
                }),
            ],
            Mode::Images(count) => std::iter::once(start)
                .chain(numbered_images(count).map(Ok))
                .chain([Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                })])
                .collect(),
            Mode::ImagesThenQuota(count) => std::iter::once(start)
                .chain(numbered_images(count).map(Ok))
                .chain([Err(ExecError::QuotaExhausted { reset_at: None })])
                .collect(),
            Mode::StartRateLimited => return Err(ExecError::RateLimited { retry_at: None }),
            Mode::StartBusy => {
                return Err(ExecError::Busy(format!("`{MODEL}` is at capacity")));
            }
            Mode::StartRateLimitedStale => {
                return Err(ExecError::RateLimited {
                    retry_at: Some(chrono::Utc::now() - chrono::Duration::minutes(1)),
                });
            }
            Mode::Image => vec![
                start,
                Ok(StreamEvent::ImageOutput {
                    media_type: "image/png".into(),
                    data: "".into(),
                }),
                Ok(StreamEvent::ImageOutput {
                    media_type: "image/webp".into(),
                    data: "UklGRg==".into(),
                }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
            Mode::ImageThenQuota => vec![
                start,
                Ok(StreamEvent::ImageOutput {
                    media_type: "image/png".into(),
                    data: "iVBORw0K".into(),
                }),
                Err(ExecError::QuotaExhausted { reset_at: None }),
            ],
            Mode::Refusal => vec![
                start,
                Ok(StreamEvent::TextDelta {
                    text: "I can't make that image".into(),
                }),
                Ok(StreamEvent::Stop {
                    reason: "refusal".into(),
                }),
            ],
            Mode::TextOnly => vec![
                start,
                Ok(StreamEvent::TextDelta {
                    text: "I cannot draw".into(),
                }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ],
            Mode::Cancelled => vec![
                start,
                Ok(StreamEvent::TextDelta {
                    text: "Drawing".into(),
                }),
                Ok(StreamEvent::Stop {
                    reason: "cancelled".into(),
                }),
            ],
        };
        Ok(futures::stream::iter(evs).boxed())
    }
}

struct SubscriptionCase {
    h: Harness,
    api: Recorder,
    prompts: Arc<Mutex<Vec<String>>>,
}

async fn subscription_case(mode: Mode) -> SubscriptionCase {
    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let backend = Arc::new(MockHarness {
        mode,
        prompts: prompts.clone(),
    });
    subscription_case_with(backend, prompts).await
}

async fn subscription_case_with(
    backend: Arc<dyn SubscriptionBackend>,
    prompts: Arc<Mutex<Vec<String>>>,
) -> SubscriptionCase {
    let api = Recorder::default();
    let base = spawn(images_upstream(
        api.clone(),
        json!({"created": 1, "data": [{"b64_json": "QVBJ"}]}),
    ))
    .await;
    let h = Harness::with(
        &format!(
            r#"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[api_providers]]
            id = "openrouter"
            dialect = "openai_chat"
            base_url = "{base}"
            model_aliases = {{ "{MODEL}" = "google/{MODEL}" }}
            [api_providers.pricing]
            per_image = 0.25
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "antigravity" }}
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
            "#
        ),
        HarnessOpts {
            backend: Some(backend),
            ..Default::default()
        },
    );
    SubscriptionCase { h, api, prompts }
}

async fn generate(h: &Harness) -> (u16, Value) {
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a red fox", "aspect_ratio": "16:9",
                   "resolution": "2K", "background": "transparent"}),
        )
        .await;
    (s.as_u16(), body_json(&body))
}

#[tokio::test]
async fn subscription_non_quota_errors_fail_over_without_locking() {
    for mode in [
        Mode::StreamError,
        Mode::StreamTransient,
        Mode::TextOnly,
        Mode::Cancelled,
    ] {
        let c = subscription_case(mode).await;
        let (s, out) = generate(&c.h).await;
        assert_eq!(s, 200, "{out}");
        assert_eq!(out["data"][0]["b64_json"], "QVBJ");
        assert_eq!(c.api.count(), 1);
        assert_eq!(c.prompts.lock().len(), 1);
        let now = c.h.router.now();
        assert!(
            c.h.router.locks().get("acct:ag-1", now).is_none(),
            "account locked on a non-quota error"
        );
        assert!(
            c.h.db
                .recent_errors(10)
                .unwrap()
                .iter()
                .any(|e| e.target.as_deref() == Some("acct:ag-1")),
            "harness error not recorded"
        );
    }
}

#[tokio::test]
async fn subscription_errors_surface_when_every_target_fails() {
    // With no API fallback the real harness error, not a generic one, is reported.
    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let h = Harness::with(
        &format!(
            r#"
            [[accounts]]
            id = "ag-1"
            provider = "antigravity"
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "subscription_pool", provider = "antigravity" }}
            "#
        ),
        HarnessOpts {
            backend: Some(Arc::new(MockHarness {
                mode: Mode::StreamError,
                prompts,
            })),
            ..Default::default()
        },
    );
    let (s, out) = generate(&h).await;
    assert_eq!(s, 503);
    assert!(out.to_string().contains("-32602"), "{out}");
}

#[tokio::test]
async fn subscription_quota_locks_the_account_and_fails_over() {
    let c = subscription_case(Mode::StreamQuota).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "QVBJ");
    assert_eq!(c.api.count(), 1);
    let now = c.h.router.now();
    let lock = c.h.router.locks().get("acct:ag-1", now).expect("locked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(lock.until > now + chrono::Duration::hours(2));
    let errors = c.h.db.recent_errors(10).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("acct:ag-1") && e.kind == "quota_exhausted"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn subscription_rate_limit_at_start_locks_briefly_and_fails_over() {
    // No retry time, or one already past: the chat path's short default lock.
    for mode in [Mode::StartRateLimited, Mode::StartRateLimitedStale] {
        let c = subscription_case(mode).await;
        let (s, out) = generate(&c.h).await;
        assert_eq!(s, 200, "{out}");
        assert_eq!(c.api.count(), 1);
        let now = c.h.router.now();
        let lock = c.h.router.locks().get("acct:ag-1", now).expect("locked");
        assert_eq!(lock.kind, LockKind::Transient);
        assert!(lock.until <= now + chrono::Duration::seconds(6), "{lock:?}");
        let errors = c.h.db.recent_errors(10).unwrap();
        assert!(
            errors
                .iter()
                .any(|e| e.target.as_deref() == Some("acct:ag-1") && e.kind == "image_generation"),
            "{errors:?}"
        );
    }
}

#[tokio::test]
async fn subscription_image_output_is_served_with_media_type() {
    let c = subscription_case(Mode::Image).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    let data = out["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{out}");
    assert_eq!(data[0]["b64_json"], "UklGRg==");
    assert_eq!(data[0]["media_type"], "image/webp");
    assert_eq!(c.api.count(), 0);
    let prompts = c.prompts.lock();
    assert_eq!(
        prompts[0],
        "a red fox\n\nImage options: aspect_ratio=16:9, resolution=2K, background=transparent"
    );
    assert!(
        c.h.router
            .locks()
            .get("acct:ag-1", c.h.router.now())
            .is_none()
    );
}

#[tokio::test]
async fn subscription_images_before_a_late_quota_error_are_served_and_lock_kept() {
    let c = subscription_case(Mode::ImageThenQuota).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "iVBORw0K");
    assert_eq!(out["data"][0]["media_type"], "image/png");
    assert_eq!(c.api.count(), 0);
    let now = c.h.router.now();
    let lock = c.h.router.locks().get("acct:ag-1", now).expect("locked");
    assert_eq!(lock.kind, LockKind::Hard);
}

/// A harness whose tool-call images only reach image requests: chat
/// (`execute`) answers in text, `execute_images` with the tool's image.
struct ToolImageHarness;

#[async_trait]
impl SubscriptionBackend for ToolImageHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::TextDelta {
                text: "chat only".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed())
    }

    async fn execute_images(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::ImageOutput {
                media_type: "image/png".into(),
                data: " VE9PTA==\n".into(),
            }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed())
    }
}

#[tokio::test]
async fn image_requests_run_the_backend_image_path() {
    let c = subscription_case_with(Arc::new(ToolImageHarness), Arc::default()).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "VE9PTA==");
    assert_eq!(out["data"][0]["media_type"], "image/png");
    assert_eq!(c.api.count(), 0);
}

/// A harness whose reply was not read in time, after `images` images.
struct StalledImageHarness {
    images: usize,
}

#[async_trait]
impl SubscriptionBackend for StalledImageHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let mut events = vec![
            Ok(StreamEvent::ImageOutput {
                media_type: "image/png".into(),
                data: "VE9PTA==".into(),
            });
            self.images
        ];
        events.push(Ok(StreamEvent::Error {
            kind: ErrorKind::CallerStalled,
            message: "not read in time".into(),
        }));
        Ok(futures::stream::iter(events).boxed())
    }
}

#[tokio::test]
async fn an_image_reply_not_read_in_time_is_no_verdict_on_the_account() {
    for (images, status) in [(0, 502), (1, 200)] {
        let c = subscription_case_with(Arc::new(StalledImageHarness { images }), Arc::default());
        let c = c.await;
        let (s, out) = generate(&c.h).await;
        assert_eq!(s, status, "{out}");
        assert_eq!(c.api.count(), 0, "no failover");
        assert!(c.h.db.recent_errors(10).unwrap().is_empty());
        let now = c.h.router.now();
        assert!(c.h.router.locks().get("acct:ag-1", now).is_none());
    }
}

async fn generate_n(h: &Harness, n: Option<u64>) -> (u16, Value) {
    let mut req = json!({"model": MODEL, "prompt": "a red fox"});
    if let Some(n) = n {
        req["n"] = json!(n);
    }
    let (s, _, body) = h.post("/v1/images/generations", req).await;
    (s.as_u16(), body_json(&body))
}

/// The harness account's billed (API-equivalent) spend and request count.
fn harness_usage(h: &Harness) -> (f64, u64) {
    let rows =
        h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    rows.iter()
        .filter(|r| r.target == "acct:ag-1")
        .fold((0.0, 0), |(usd, n), r| {
            (usd + r.api_equiv_usd, n + r.requests)
        })
}

#[tokio::test]
async fn subscription_images_are_capped_at_n() {
    for (count, n, want) in [
        (3, Some(2), 2),
        (2, None, 1),
        (3, Some(1), 1),
        (2, Some(5), 2),
    ] {
        let c = subscription_case(Mode::Images(count)).await;
        let (s, out) = generate_n(&c.h, n).await;
        assert_eq!(s, 200, "{out}");
        let got: Vec<&str> = out["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["b64_json"].as_str().unwrap())
            .collect();
        let expect: Vec<String> = (0..want).map(|i| format!("img-{i}")).collect();
        assert_eq!(got, expect, "count={count} n={n:?}");
        let (usd, requests) = harness_usage(&c.h);
        assert_eq!(requests, 1, "count={count} n={n:?}");
        assert!(
            (usd - 0.25 * want as f64).abs() < 1e-9,
            "count={count} n={n:?}: billed {usd}"
        );
        assert_eq!(c.api.count(), 0);
        assert!(
            c.h.router
                .locks()
                .get("acct:ag-1", c.h.router.now())
                .is_none()
        );
    }
}

#[tokio::test]
async fn subscription_cap_still_drains_to_a_late_quota_error() {
    // `n` images arrive early; the stream keeps going until its quota error,
    // which still locks the account.
    let c = subscription_case(Mode::ImagesThenQuota(3)).await;
    let (s, out) = generate_n(&c.h, Some(2)).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"].as_array().unwrap().len(), 2, "{out}");
    assert_eq!(c.api.count(), 0);
    let now = c.h.router.now();
    let lock = c.h.router.locks().get("acct:ag-1", now).expect("locked");
    assert_eq!(lock.kind, LockKind::Hard);
    let (usd, _) = harness_usage(&c.h);
    assert!((usd - 0.5).abs() < 1e-9, "billed {usd}");
}

#[tokio::test]
async fn subscription_stale_quota_reset_falls_back_to_the_hour_lock() {
    let c = subscription_case(Mode::StreamQuotaStale).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "QVBJ");
    assert_eq!(c.api.count(), 1);
    let now = c.h.router.now();
    let lock =
        c.h.router
            .locks()
            .get("acct:ag-1", now)
            .expect("a past reset must not leave the account unlocked");
    assert_eq!(lock.kind, LockKind::Hard);
    assert!(
        lock.until > now + chrono::Duration::minutes(59)
            && lock.until <= now + chrono::Duration::hours(1),
        "{lock:?}"
    );
}

/// A strict Gemini test harness: the recorder, and a router with a key.
async fn gemini_case(reply: Value) -> (Harness, Recorder) {
    let rec = Recorder::default();
    let base = spawn(strict_gemini_with(rec.clone(), Arc::default(), reply)).await;
    let h = Harness::new(&gemini_cfg(&base));
    h.add_key("gem", "gem-test-key-0001");
    (h, rec)
}

#[tokio::test]
async fn gemini_native_edits_with_input_references() {
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({
                "model": MODEL, "prompt": "make the sky purple",
                "input_references": [
                    {"type": "image_url",
                     "image_url": {"url": "data:image/png;charset=utf-8;base64,AAAA"}},
                    {"image_url": "https://example.invalid/ref.JPG?sig=abc#x"},
                    {"url": "https://example.invalid/ref.webp"}
                ]
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    let sent = rec.last_body();
    assert_eq!(
        sent["contents"],
        json!([{"role": "user", "parts": [
            {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
            {"fileData": {"mimeType": "image/jpeg",
                          "fileUri": "https://example.invalid/ref.JPG?sig=abc#x"}},
            {"fileData": {"mimeType": "image/webp",
                          "fileUri": "https://example.invalid/ref.webp"}},
            {"text": "make the sky purple"}
        ]}])
    );
    // One image: no `candidateCount`, nothing else to configure.
    assert_eq!(
        sent["generationConfig"],
        json!({"responseModalities": ["TEXT", "IMAGE"]})
    );
}

#[tokio::test]
async fn gemini_native_upscale_sends_images_only() {
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    for prompt in [
        None,
        Some(Value::Null),
        Some(json!("")),
        Some(json!("  ")),
        Some(json!("make it sharper")),
    ] {
        let mut req = json!({
            "model": MODEL, "task": "upscale", "resolution": "8k", "aspect_ratio": "16:9",
            "thinking_level": "high", "background": "opaque",
            "input_references": [
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/AA=="}},
                {"url": "https://example.invalid/small.png"}
            ]
        });
        if let Some(p) = &prompt {
            req["prompt"] = p.clone();
        }
        let (s, _, body) = h.post("/v1/images/generations", req).await;
        assert_eq!(s, 200, "{prompt:?}: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            rec.last_body(),
            json!({
                "contents": [{"role": "user", "parts": [
                    {"inlineData": {"mimeType": "image/jpeg", "data": "/9j/AA=="}},
                    {"fileData": {"mimeType": "image/png",
                                  "fileUri": "https://example.invalid/small.png"}}
                ]}],
                "generationConfig": {
                    "responseModalities": ["IMAGE"],
                    "imageConfig": {"imageSize": "8K", "background": "OPAQUE", "task": "UPSCALE"}
                }
            }),
            "{prompt:?}"
        );
    }
}

#[tokio::test]
async fn bad_image_inputs_are_refused_before_any_upstream() {
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let fifteen: Vec<Value> = (0..15)
        .map(|i| json!({"url": format!("https://example.invalid/{i}.png")}))
        .collect();
    let one = json!([{"url": "https://example.invalid/a.png"}]);
    for (req, why) in [
        (
            json!({"task": "upscale"}),
            "task UPSCALE requires 1 to 14 input_references",
        ),
        (
            json!({"task": "UPSCALE", "input_references": [], "prompt": "x"}),
            "task UPSCALE requires 1 to 14 input_references",
        ),
        (
            json!({"task": "upscale", "input_references": null}),
            "task UPSCALE requires 1 to 14 input_references",
        ),
        (
            json!({"task": "upscale", "prompt": 5, "input_references": one}),
            "prompt must be a string",
        ),
        (
            json!({"prompt": "x", "input_references": fifteen}),
            "at most 14 input_references are supported",
        ),
        (
            json!({"task": "upscale", "input_references": fifteen}),
            "at most 14 input_references are supported",
        ),
        (
            json!({"prompt": "x", "input_references": "https://example.invalid/a.png"}),
            "input_references must be an array",
        ),
        (
            json!({"prompt": "x", "input_references": [{"url": "ftp://example.invalid/a.png"}]}),
            "input_references[0]",
        ),
        (
            json!({"prompt": "x", "input_references": [{"url": "data:text/html;base64,PGI+"}]}),
            "input_references[0]",
        ),
        (
            json!({"prompt": "x", "input_references": [{"url": "gs://bucket/a.png"}]}),
            "input_references[0]",
        ),
        (
            json!({"prompt": "x", "input_references": [
                {"url": "https://example.invalid/a.png"},
                {"url": "http://example.invalid/a.png"}
            ]}),
            "input_references[1]",
        ),
        (
            json!({"prompt": "x", "input_references": [{"url": "https://example.invalid/a b.png"}]}),
            "input_references[0]",
        ),
        // Only an upscale may leave out its prompt.
        (json!({"input_references": one}), "missing `prompt`"),
    ] {
        let mut req = req;
        req["model"] = json!(MODEL);
        let (s, _, body) = h.post("/v1/images/generations", req.clone()).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(s, 400, "{req}: {text}");
        assert!(text.contains(why), "{req}: {text}");
    }
    assert_eq!(rec.count(), 0);
}

#[tokio::test]
async fn gemini_native_svg_layering_returns_every_answer_image_but_no_drafts() {
    let reply = json!({"candidates": [{"content": {"role": "model", "parts": [
        {"text": "Layering the logo.", "thought": true},
        {"inlineData": {"mimeType": "image/png", "data": "RFJBRlQ="}, "thought": true},
        {"inlineData": {"mimeType": "image/svg+xml", "data": "PHN2Zz4="}},
        {"inlineData": {"mimeType": "image/png", "data": " UFJFVklFVw==\n"}}
    ]}, "finishReason": "STOP"}]});
    let (h, rec) = gemini_case(reply).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a fox logo", "task": "svg_layering",
                   "thinking_level": "medium", "output_format": "svg"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        body_json(&body)["data"],
        json!([
            {"b64_json": "PHN2Zz4=", "media_type": "image/svg+xml"},
            {"b64_json": "UFJFVklFVw==", "media_type": "image/png"}
        ])
    );
    let sent = rec.last_body();
    assert_eq!(
        sent["generationConfig"],
        json!({
            "responseModalities": ["TEXT", "IMAGE"],
            "imageConfig": {"task": "SVG_LAYERING"},
            "thinkingConfig": {"thinkingLevel": "MEDIUM"}
        })
    );
}

#[tokio::test]
async fn gemini_native_8k_with_background_and_thinking() {
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a harbour at dusk", "resolution": "8K",
                   "aspect_ratio": "4:5", "background": "transparent",
                   "thinking_level": "HIGH", "n": 1}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        rec.last_body()["generationConfig"],
        json!({
            "responseModalities": ["TEXT", "IMAGE"],
            "imageConfig": {"aspectRatio": "4:5", "imageSize": "8K", "background": "TRANSPARENT"},
            "thinkingConfig": {"thinkingLevel": "HIGH"}
        })
    );
}

#[tokio::test]
async fn gemini_native_image_sizes_follow_the_model() {
    // Nano Banana 3 has no 512: it is dropped, not refused.
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat", "resolution": "512"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert!(
        rec.last_body()["generationConfig"]
            .get("imageConfig")
            .is_none()
    );

    // Another Gemini image model behind the same route takes 512, not 8K.
    let rec = Recorder::default();
    let paths: Arc<Mutex<Vec<String>>> = Arc::default();
    let base = spawn(strict_gemini(rec.clone(), paths.clone())).await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{base}"
        model_aliases = {{ "{MODEL}" = "gemini-3.1-flash-image-preview" }}
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        "#
    ));
    for (size, want) in [("512", Some(json!({"imageSize": "512"}))), ("8K", None)] {
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "a cat", "resolution": size}),
            )
            .await;
        assert_eq!(s, 200, "{size}: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            paths.lock().last().unwrap(),
            "/v1beta/models/gemini-3.1-flash-image-preview:generateContent"
        );
        assert_eq!(
            rec.last_body()["generationConfig"]
                .get("imageConfig")
                .cloned(),
            want,
            "{size}"
        );
    }
}

/// A Gemini upstream that answers every request with `status`.
fn failing_gemini(rec: Recorder, status: u16) -> Router {
    Router::new().fallback(post(move |h: HeaderMap, b: Bytes| {
        let rec = rec.clone();
        async move {
            rec.record(&h, &b);
            json_resp(
                status,
                json!({"error": {"code": status, "message": "try again later"}}),
            )
        }
    }))
}

/// Gemini first, then OpenRouter, as separate tiers.
fn gemini_then_openrouter_cfg(gem: &str, openrouter: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{gem}"
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{openrouter}"
        model_aliases = {{ "{MODEL}" = "google/{MODEL}" }}
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        "#
    )
}

/// Gemini (strict, or answering `status`) then OpenRouter answering `reply`.
async fn two_tier_case(gemini_status: Option<u16>, reply: Value) -> (Harness, Recorder, Recorder) {
    let (gem, or) = (Recorder::default(), Recorder::default());
    let gem_app = match gemini_status {
        Some(status) => failing_gemini(gem.clone(), status),
        None => strict_gemini(gem.clone(), Arc::default()),
    };
    let gem_base = spawn(gem_app).await;
    let or_base = spawn(images_upstream(or.clone(), reply)).await;
    let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
    (h, gem, or)
}

#[tokio::test]
async fn more_than_one_image_skips_gemini_for_the_next_tier() {
    let two = json!({"created": 1, "data": [{"b64_json": "QQ=="}, {"b64_json": "Qg=="}]});
    let (h, gem, or) = two_tier_case(None, two.clone()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "two cats", "n": 2}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body)["data"].as_array().unwrap().len(), 2);
    assert_eq!((gem.count(), or.count()), (0, 1));
    assert_eq!(or.last_body()["n"], 2);

    // One image still goes to Gemini first.
    let (s, _, _) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "one cat", "n": 1}),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!((gem.count(), or.count()), (1, 1));
    assert!(
        gem.last_body()["generationConfig"]
            .get("candidateCount")
            .is_none()
    );

    // Gemini alone cannot serve it.
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "two cats", "n": 2}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert!(text.contains("does not support n > 1"), "{text}");
    assert_eq!(rec.count(), 0);
}

/// An OpenAI-style images upstream that, like OpenRouter, answers 400 to a
/// `background` or `output_format` it does not spell that way, and to an
/// `input_references` entry not in the full `image_url` shape. It takes any
/// `resolution`: on loopback it is not OpenRouter's host, so that one arrives
/// as the client sent it.
fn strict_openai_style(rec: Recorder) -> Router {
    Router::new().route(
        "/images/generations",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                let sent = body_json(&b);
                for (field, allowed) in [
                    ("background", &["auto", "transparent", "opaque"][..]),
                    ("output_format", &["png", "jpeg", "webp", "svg", "gif"][..]),
                ] {
                    if let Some(v) = sent.get(field)
                        && !v.as_str().is_some_and(|v| allowed.contains(&v))
                    {
                        let msg = format!("invalid_value: {field}: {v}");
                        return json_resp(400, json!({"error": {"code": 400, "message": msg}}));
                    }
                }
                let refs = sent.get("input_references").and_then(Value::as_array);
                for (i, r) in refs.into_iter().flatten().enumerate() {
                    if r["type"] != "image_url" || !r["image_url"]["url"].is_string() {
                        let msg = format!("invalid_value: input_references[{i}]: {r}");
                        return json_resp(400, json!({"error": {"code": 400, "message": msg}}));
                    }
                }
                json_resp(200, json!({"created": 1, "data": [{"b64_json": "QQ=="}]}))
            }
        }),
    )
}

/// Gemini (strict, or answering `status`) then [`strict_openai_style`].
async fn strict_two_tier_case(gemini_status: Option<u16>) -> (Harness, Recorder, Recorder) {
    let (gem, or) = (Recorder::default(), Recorder::default());
    let gem_app = match gemini_status {
        Some(status) => failing_gemini(gem.clone(), status),
        None => strict_gemini(gem.clone(), Arc::default()),
    };
    let gem_base = spawn(gem_app).await;
    let or_base = spawn(strict_openai_style(or.clone())).await;
    let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
    (h, gem, or)
}

#[tokio::test]
async fn the_next_tier_gets_its_own_option_spelling_when_gemini_does_not_serve() {
    // Gemini fails over, then is skipped (`n` above one).
    for (gemini_status, n, gemini_calls) in [(Some(500), 1, 1), (Some(429), 1, 1), (None, 2, 0)] {
        let case = format!("{gemini_status:?} n={n}");
        let (h, gem, or) = strict_two_tier_case(gemini_status).await;
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({
                    "model": MODEL, "prompt": "a sticker", "n": n,
                    "background": "TRANSPARENT", "resolution": "2k", "output_format": "PNG"
                }),
            )
            .await;
        assert_eq!(s, 200, "{case}: {}", String::from_utf8_lossy(&body));
        assert_eq!((gem.count(), or.count()), (gemini_calls, 1), "{case}");
        // The whole body: nothing the client did not send is added, and
        // `resolution` is respelled for OpenRouter's own host only.
        assert_eq!(
            or.last_body(),
            json!({
                "model": format!("google/{MODEL}"), "prompt": "a sticker", "n": n,
                "background": "transparent", "resolution": "2k", "output_format": "png"
            }),
            "{case}"
        );
        // Gemini still gets its own spelling.
        if gemini_calls > 0 {
            assert_eq!(
                gem.last_body()["generationConfig"]["imageConfig"],
                json!({"imageSize": "2K", "background": "TRANSPARENT"}),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn the_next_tier_gets_full_shape_references_when_gemini_fails() {
    // Gemini answers a 5xx, then cannot be reached at all.
    for gemini_status in [Some(500), None] {
        let case = format!("{gemini_status:?}");
        let (gem, or) = (Recorder::default(), Recorder::default());
        let gem_base = match gemini_status {
            Some(status) => spawn(failing_gemini(gem.clone(), status)).await,
            None => {
                // A port nothing listens on: the connection is refused.
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                format!("http://{}", l.local_addr().unwrap())
            }
        };
        let or_base = spawn(strict_openai_style(or.clone())).await;
        let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({
                    "model": MODEL, "prompt": "in this style",
                    "input_references": [
                        {"url": "data:image/png;base64,AAAA"},
                        {"image_url": "https://example.invalid/b.png"}
                    ]
                }),
            )
            .await;
        let out = body_json(&body);
        assert_eq!(s, 200, "{case}: {out}");
        assert_eq!(out["data"][0]["b64_json"], "QQ==", "{case}: {out}");
        let gemini_calls = usize::from(gemini_status.is_some());
        assert_eq!((gem.count(), or.count()), (gemini_calls, 1), "{case}");
        assert_eq!(
            or.last_body(),
            json!({
                "model": format!("google/{MODEL}"), "prompt": "in this style",
                "input_references": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                    {"type": "image_url", "image_url": {"url": "https://example.invalid/b.png"}}
                ]
            }),
            "{case}"
        );
    }
}

#[tokio::test]
async fn undocumented_image_options_pass_through_unchanged() {
    let rec = Recorder::default();
    let base = spawn(images_upstream(
        rec.clone(),
        json!({"data": [{"b64_json": "QQ=="}]}),
    ))
    .await;
    let h = Harness::new(&openrouter_cfg(&base));
    for options in [
        json!({"background": " Checkerboard ", "resolution": "16k", "output_format": "AVIF"}),
        json!({"background": null, "resolution": 2, "output_format": ["PNG"]}),
        json!({"background": "", "quality": "HIGH", "aspect_ratio": " 16:9 "}),
        json!({}),
    ] {
        let mut req = options.clone();
        req["model"] = json!(MODEL);
        req["prompt"] = json!("a cat");
        let mut want = req.clone();
        want["model"] = json!(format!("google/{MODEL}"));
        let (s, _, body) = h.post("/v1/images/generations", req).await;
        assert_eq!(s, 200, "{options}: {}", String::from_utf8_lossy(&body));
        assert_eq!(rec.last_body(), want, "{options}");
    }
}

#[tokio::test]
async fn gemini_tasks_never_fall_back_to_other_providers() {
    let refs = json!([{"url": "https://example.invalid/small.png"}]);
    for status in [429, 500] {
        for req in [
            json!({"task": "upscale", "input_references": refs}),
            json!({"task": "upscale", "prompt": "sharper", "input_references": refs}),
            json!({"task": "svg_layering", "prompt": "a fox logo"}),
        ] {
            let (h, gem, or) =
                two_tier_case(Some(status), json!({"data": [{"b64_json": "QQ=="}]})).await;
            let mut req = req;
            req["model"] = json!(MODEL);
            let (s, _, body) = h.post("/v1/images/generations", req.clone()).await;
            let text = String::from_utf8_lossy(&body);
            assert_eq!(s, 503, "{status} {req}: {text}");
            // The caller sees Gemini's own error, not the later skip.
            assert!(text.contains("try again later"), "{status} {req}: {text}");
            assert!(!text.contains("cannot run task"), "{status} {req}: {text}");
            assert_eq!((gem.count(), or.count()), (1, 0), "{status} {req}");
        }
    }
}

#[tokio::test]
async fn references_gemini_cannot_take_skip_it() {
    for url in [
        "https://example.invalid/raw",
        "https://example.invalid/anim.gif",
        "data:image/gif;base64,R0lGOD",
    ] {
        let refs = json!([{"url": "https://example.invalid/ok.png"}, {"url": url}]);
        // An ordinary generation goes on to OpenRouter, every reference in its
        // full shape and its URL as sent.
        let (h, gem, or) = two_tier_case(None, json!({"data": [{"b64_json": "QQ=="}]})).await;
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "in this style", "input_references": refs}),
            )
            .await;
        assert_eq!(s, 200, "{url}: {}", String::from_utf8_lossy(&body));
        assert_eq!((gem.count(), or.count()), (0, 1), "{url}");
        assert_eq!(
            or.last_body()["input_references"],
            json!([
                {"type": "image_url", "image_url": {"url": "https://example.invalid/ok.png"}},
                {"type": "image_url", "image_url": {"url": url}}
            ]),
            "{url}"
        );

        // An upscale has nowhere else to go.
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "task": "upscale", "input_references": refs}),
            )
            .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(s, 503, "{url}: {text}");
        assert_eq!((gem.count(), or.count()), (0, 1), "{url}");

        // Gemini alone says why.
        let (h, rec) = gemini_case(gemini_default_reply()).await;
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "in this style", "input_references": refs}),
            )
            .await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(s, 503, "{url}: {text}");
        assert!(
            text.contains("cannot take these input_references"),
            "{url}: {text}"
        );
        assert_eq!(rec.count(), 0, "{url}");
    }
}

/// A harness that records every image request and answers `count` images:
/// an SVG, then PNGs.
struct LayeringHarness {
    count: usize,
    seen: Arc<Mutex<Vec<CanonicalRequest>>>,
}

#[async_trait]
impl SubscriptionBackend for LayeringHarness {
    async fn execute(
        &self,
        _account: &AccountConfig,
        req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.seen.lock().push(req.clone());
        let evs: Vec<Result<StreamEvent, ExecError>> = (0..self.count)
            .map(|i| {
                Ok(StreamEvent::ImageOutput {
                    media_type: if i == 0 { "image/svg+xml" } else { "image/png" }.into(),
                    data: format!("part-{i}"),
                })
            })
            .chain([Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            })])
            .collect();
        Ok(futures::stream::iter(evs).boxed())
    }
}

fn served(out: &Value) -> Vec<(String, String)> {
    out["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["media_type"].as_str().unwrap().to_string(),
                d["b64_json"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn subscription_gets_reference_images_and_task_hints() {
    let seen: Arc<Mutex<Vec<CanonicalRequest>>> = Arc::default();
    let c = subscription_case_with(
        Arc::new(LayeringHarness {
            count: 3,
            seen: seen.clone(),
        }),
        Arc::default(),
    )
    .await;
    let (s, _, body) =
        c.h.post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a fox logo", "task": "svg_layering",
            "thinking_level": "medium",
            "input_references": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"url": "https://example.invalid/style.png"}
            ]}),
        )
        .await;
    let out = body_json(&body);
    assert_eq!(s, 200, "{out}");
    // SVG layering yields an SVG and its preview: two images for `n: 1`.
    assert_eq!(
        served(&out),
        vec![
            ("image/svg+xml".to_string(), "part-0".to_string()),
            ("image/png".to_string(), "part-1".to_string()),
        ]
    );
    assert_eq!(c.api.count(), 0);
    let seen = seen.lock();
    assert_eq!(
        seen[0].messages[0].content,
        vec![
            ContentPart::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "AAAA".into()
                }
            },
            ContentPart::Image {
                source: ImageSource::Url {
                    url: "https://example.invalid/style.png".into()
                }
            },
            ContentPart::Text {
                text: "a fox logo\n\nImage options: task=svg_layering, thinking_level=medium"
                    .into()
            },
        ]
    );
}

#[tokio::test]
async fn subscription_upscale_returns_one_image_per_reference() {
    let seen: Arc<Mutex<Vec<CanonicalRequest>>> = Arc::default();
    let c = subscription_case_with(
        Arc::new(LayeringHarness {
            count: 4,
            seen: seen.clone(),
        }),
        Arc::default(),
    )
    .await;
    let refs: Vec<Value> = (0..3)
        .map(|i| json!({"url": format!("https://example.invalid/{i}.png")}))
        .collect();
    let (s, _, body) =
        c.h.post(
            "/v1/images/generations",
            json!({"model": MODEL, "task": "upscale", "resolution": "4K",
                   "input_references": refs}),
        )
        .await;
    let out = body_json(&body);
    assert_eq!(s, 200, "{out}");
    assert_eq!(served(&out).len(), 3, "{out}");
    let seen = seen.lock();
    let content = &seen[0].messages[0].content;
    assert_eq!(content.len(), 4);
    assert_eq!(
        content[3],
        ContentPart::Text {
            text: "Image options: resolution=4K, task=upscale".into()
        }
    );
}

#[tokio::test]
async fn upscale_with_n_above_one_still_runs_on_gemini() {
    // An upscale yields one image per reference whatever `n` says, so `n`
    // never sends it away from Gemini (the only provider that runs it).
    let (h, rec) = gemini_case(gemini_default_reply()).await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "task": "upscale", "n": 2, "input_references": [
                {"url": "https://example.invalid/a.png"},
                {"url": "data:image/png;base64,iVBO\nRw0K"}
            ]}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let sent = rec.last_body();
    assert!(
        sent["generationConfig"].get("candidateCount").is_none(),
        "{sent}"
    );
    assert_eq!(
        sent["contents"][0]["parts"],
        json!([
            {"fileData": {"mimeType": "image/png", "fileUri": "https://example.invalid/a.png"}},
            {"inlineData": {"mimeType": "image/png", "data": "iVBORw0K"}}
        ])
    );
}

#[tokio::test]
async fn skip_reasons_never_hide_an_upstream_error() {
    let refs = json!([{"url": "https://example.invalid/raw"}]);
    let (h, gem, or) = two_tier_case(Some(429), json!({"data": [{"b64_json": "QQ=="}]})).await;
    // Gemini is rate limited, then OpenRouter is skipped (it cannot run the
    // task): the caller sees the rate limit, not the skip.
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "task": "svg_layering", "prompt": "a logo"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert!(text.contains("try again later"), "{text}");
    assert_eq!((gem.count(), or.count()), (1, 0));
    // With nothing but skips, the last skip reason is reported.
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "task": "upscale", "input_references": refs}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert!(text.contains("cannot run task UPSCALE"), "{text}");
    assert_eq!((gem.count(), or.count()), (1, 0));
}

/// Runs each account in its own [`Mode`].
struct PerAccountHarness {
    modes: Vec<(&'static str, Mode)>,
    prompts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for PerAccountHarness {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let mode = self
            .modes
            .iter()
            .find(|(id, _)| *id == account.id)
            .map(|(_, m)| m.clone())
            .expect("a mode for every account");
        MockHarness {
            mode,
            prompts: self.prompts.clone(),
        }
        .execute(account, req, ctx)
        .await
    }
}

/// Harness accounts `ids` (in priority order) behind the image model, with
/// no API fallback, each running in its own mode.
fn subscription_only(modes: Vec<(&'static str, Mode)>) -> Harness {
    let accounts: String = modes
        .iter()
        .map(|(id, _)| format!("[[accounts]]\nid = \"{id}\"\nprovider = \"antigravity\"\n"))
        .collect();
    let list = modes
        .iter()
        .map(|(id, _)| format!("\"{id}\""))
        .collect::<Vec<_>>()
        .join(", ");
    Harness::with(
        &format!(
            r#"
            {accounts}
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            strategy = "strict_priority"
            target = {{ kind = "subscription_pool", provider = "antigravity", accounts = [{list}] }}
            "#
        ),
        HarnessOpts {
            backend: Some(Arc::new(PerAccountHarness {
                modes,
                prompts: Arc::default(),
            })),
            ..Default::default()
        },
    )
}

fn image_generation_rows(h: &Harness, target: &str) -> usize {
    h.db.recent_errors(50)
        .unwrap()
        .iter()
        .filter(|e| e.target.as_deref() == Some(target) && e.kind == "image_generation")
        .count()
}

#[tokio::test]
async fn subscription_busy_fails_over_without_a_lock_or_an_error_record() {
    let c = subscription_case(Mode::StartBusy).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "QVBJ");
    assert_eq!(c.api.count(), 1);
    let now = c.h.router.now();
    assert!(c.h.router.locks().get("acct:ag-1", now).is_none());
    let errors = c.h.db.recent_errors(10).unwrap();
    assert!(
        !errors
            .iter()
            .any(|e| e.target.as_deref() == Some("acct:ag-1")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn all_busy_reports_busy_and_never_hides_a_real_failure() {
    // Every account busy: the busy message is reported, nothing is recorded.
    let h = subscription_only(vec![("ag-1", Mode::StartBusy), ("ag-2", Mode::StartBusy)]);
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a red fox"}),
        )
        .await;
    let out = body_json(&body);
    assert_eq!(s, 503, "{out}");
    assert!(out.to_string().contains("at capacity"), "{out}");
    // A busy account frees up soon: the busy floor, as chat sends it.
    assert_eq!(hd["retry-after"], "2", "{hd:?}");
    for id in ["acct:ag-1", "acct:ag-2"] {
        assert_eq!(image_generation_rows(&h, id), 0);
        assert!(h.router.locks().get(id, h.router.now()).is_none());
    }

    // A real failure on one account is reported over a later busy one.
    let h = subscription_only(vec![
        ("ag-1", Mode::StreamTransient),
        ("ag-2", Mode::StartBusy),
    ]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 503, "{out}");
    assert!(
        out.to_string().contains("harness exited unexpectedly"),
        "{out}"
    );
    assert_eq!(image_generation_rows(&h, "acct:ag-1"), 1);
    assert_eq!(image_generation_rows(&h, "acct:ag-2"), 0);
    assert!(h.router.locks().get("acct:ag-2", h.router.now()).is_none());
}

fn image_events(
    h: &Harness,
    kind: pill_router_core::events::ActivityEventKind,
) -> Vec<pill_router_core::events::ActivityEvent> {
    h.db.query_activity_events(&pill_router_core::events::ActivityQuery {
        kind: Some(kind),
        ..Default::default()
    })
    .unwrap()
    .events
}

#[tokio::test]
async fn a_harness_limit_on_images_logs_the_pause_and_the_paid_spill_once() {
    use pill_router_core::events::ActivityEventKind;
    let c = subscription_case(Mode::StreamQuota).await;
    for _ in 0..2 {
        let (s, out) = generate(&c.h).await;
        assert_eq!(s, 200, "{out}");
        assert_eq!(out["data"][0]["b64_json"], "QVBJ");
    }
    // The harness tried once; the second request went straight to the paid
    // API with the account paused.
    assert_eq!(c.prompts.lock().len(), 1);
    assert_eq!(c.api.count(), 2);
    let locks = image_events(&c.h, ActivityEventKind::QuotaLock);
    assert_eq!(locks.len(), 1, "{locks:?}");
    assert_eq!(locks[0].account_id.as_deref(), Some("ag-1"));
    assert_eq!(locks[0].model.as_deref(), Some(MODEL));
    assert_eq!(locks[0].detail.as_ref().unwrap()["why"], "limit");
    let spills = image_events(&c.h, ActivityEventKind::PaidApiSpill);
    assert_eq!(spills.len(), 1, "{spills:?}");
    assert_eq!(spills[0].target.as_deref(), Some("api:openrouter"));
    assert!(spills[0].summary.contains(MODEL), "{}", spills[0].summary);
}

#[tokio::test]
async fn a_busy_harness_on_images_logs_nothing_but_the_spill() {
    use pill_router_core::events::ActivityEventKind;
    let c = subscription_case(Mode::StartBusy).await;
    let (s, out) = generate(&c.h).await;
    assert_eq!(s, 200, "{out}");
    assert!(image_events(&c.h, ActivityEventKind::QuotaLock).is_empty());
    assert!(image_events(&c.h, ActivityEventKind::AccountSwitch).is_empty());
    assert_eq!(image_events(&c.h, ActivityEventKind::PaidApiSpill).len(), 1);
}

/// Gemini (priced per token, with a key) then OpenRouter, as separate
/// tiers; `gem_breaker` is Gemini's `[api_providers.breaker]` table (none
/// when empty).
fn priced_gemini_then_openrouter_cfg_with(
    gem: &str,
    openrouter: &str,
    gem_breaker: &str,
) -> String {
    let gem_breaker = if gem_breaker.is_empty() {
        String::new()
    } else {
        format!("[api_providers.breaker]\n{gem_breaker}")
    };
    format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{gem}"
        [api_providers.pricing]
        input_per_mtok = 2.0
        output_per_mtok = 30.0
        per_image = 0.1
        {gem_breaker}
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{openrouter}"
        model_aliases = {{ "{MODEL}" = "google/{MODEL}" }}
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        "#
    )
}

const GEM_KEY: &str = "sk-test-gemini-no-image-4242";

/// Gemini answering `reply` (a valid request), then OpenRouter answering
/// one image; Gemini has a key.
async fn gemini_reply_case(reply: Value) -> (Harness, Recorder, Recorder, String) {
    gemini_reply_case_with(reply, "").await
}

/// As [`gemini_reply_case`], with `gem_breaker` as Gemini's breaker table.
async fn gemini_reply_case_with(
    reply: Value,
    gem_breaker: &str,
) -> (Harness, Recorder, Recorder, String) {
    let (gem, or) = (Recorder::default(), Recorder::default());
    let gem_base = spawn(strict_gemini_with(gem.clone(), Arc::default(), reply)).await;
    let or_base = spawn(images_upstream(
        or.clone(),
        json!({"created": 1, "data": [{"b64_json": "T1I="}]}),
    ))
    .await;
    let h = Harness::new(&priced_gemini_then_openrouter_cfg_with(
        &gem_base,
        &or_base,
        gem_breaker,
    ));
    h.add_key("gem", GEM_KEY);
    (h, gem, or, gem_base)
}

/// Neither the upstream URL, its key, the prompt nor safety ratings appear
/// in the client body or the error ledger.
fn assert_redacted(h: &Harness, body: &[u8], base: &str, prompt: &str) {
    let host = base.trim_start_matches("http://");
    let text = String::from_utf8_lossy(body).to_string();
    let rows = format!("{:?}", h.db.recent_errors(50).unwrap());
    for (what, hay) in [("body", &text), ("errors", &rows)] {
        for needle in [host, GEM_KEY, prompt, "safetyRatings", "HARM_CATEGORY"] {
            assert!(!hay.contains(needle), "{what} leaks {needle}: {hay}");
        }
    }
}

#[tokio::test]
async fn a_gemini_blocked_prompt_is_refused_without_failover() {
    let reply = json!({
        "promptFeedback": {"blockReason": "SAFETY", "safetyRatings": [
            {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "probability": "HIGH"}
        ]},
        "usageMetadata": {"promptTokenCount": 1000, "totalTokenCount": 1000}
    });
    let (h, gem, or, base) = gemini_reply_case(reply).await;
    let (rec, _) =
        h.db.create_api_key(&pill_router_core::storage::NewApiKey {
            name: "ci".into(),
            allowed_models: vec![MODEL.into()],
            ..Default::default()
        })
        .unwrap();
    let caller = pill_router_core::CallerIdentity {
        api_key_id: Some(rec.id.clone()),
        allowed_models: rec.allowed_models.clone(),
        private: false,
    };
    let app = h.app.clone().layer(axum::Extension(caller));
    let prompt = "a secret prompt about a fox";
    let req = axum::http::Request::post("/v1/images/generations")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            json!({"model": MODEL, "prompt": prompt}).to_string(),
        ))
        .unwrap();
    let (s, hd, body) = send(app, req).await;
    assert_eq!(s, 400, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        error_of(&body),
        json!({
            "message": "image request refused by upstream: SAFETY",
            "type": "invalid_request_error",
            "code": "content_policy_violation"
        })
    );
    assert!(hd.get("retry-after").is_none());
    // Stopped at once: Tier 2 (the same Google model) is never paid.
    assert_eq!((gem.count(), or.count()), (1, 0));
    assert!(breaker_closed(&h, "gem", MODEL));
    assert!(h.router.locks().get("api:gem", h.router.now()).is_none());
    // The paid attempt is on the ledger and the caller's spend:
    // 1000 prompt tokens at $2/M.
    let (n, input, usd) = usage_of(&h, "api:gem");
    assert_eq!((n, input), (1, 1000));
    assert!((usd - 0.002).abs() < 1e-9, "{usd}");
    let spent = h.db.list_api_keys().unwrap()[0].spent_usd;
    assert!((spent - 0.002).abs() < 1e-9, "{spent}");
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("api:gem")
            && e.kind == "image_generation"
            && e.status == Some(200)
            && e.message == "image request refused by upstream: SAFETY"),
        "{errors:?}"
    );
    assert_redacted(&h, &body, &base, prompt);
}

#[tokio::test]
async fn a_gemini_image_safety_finish_is_refused_without_failover() {
    let reply = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "I can't draw that"}]},
            "finishReason": "IMAGE_SAFETY",
            "safetyRatings": [{"category": "HARM_CATEGORY_X", "probability": "HIGH"}]
        }],
        "usageMetadata": {"promptTokenCount": 500, "candidatesTokenCount": 100}
    });
    let (h, gem, or, base) = gemini_reply_case(reply).await;
    let prompt = "a fox in a forest";
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": prompt}),
        )
        .await;
    assert_eq!(s, 400, "{}", String::from_utf8_lossy(&body));
    let e = error_of(&body);
    assert_eq!(e["code"], "content_policy_violation");
    assert_eq!(
        e["message"],
        "image request refused by upstream: IMAGE_SAFETY"
    );
    assert_eq!((gem.count(), or.count()), (1, 0));
    assert!(breaker_closed(&h, "gem", MODEL));
    // 500 × $2/M + 100 × $30/M.
    let (n, _, usd) = usage_of(&h, "api:gem");
    assert_eq!(n, 1);
    assert!((usd - 0.004).abs() < 1e-9, "{usd}");
    assert_redacted(&h, &body, &base, prompt);
}

#[tokio::test]
async fn a_gemini_text_only_stop_fails_over_to_tier_two() {
    let reply = json!({"candidates": [{
        "content": {"role": "model", "parts": [{"text": "Here is a description."}]},
        "finishReason": "STOP"
    }]});
    let (h, gem, or, _) = gemini_reply_case_with(reply, "failure_threshold = 1").await;
    for round in 1..=2 {
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "a cat"}),
            )
            .await;
        assert_eq!(s, 200, "{round}: {}", String::from_utf8_lossy(&body));
        assert_eq!(body_json(&body)["data"][0]["b64_json"], "T1I=");
        // A breaker that opens on one failure stays closed: the second
        // request still reaches Tier 1.
        assert_eq!((gem.count(), or.count()), (round, round));
        assert!(breaker_closed(&h, "gem", MODEL), "{round}");
    }
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("api:gem")
            && e.message == "upstream returned no image (STOP)"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn refusals_never_open_the_tier_one_breaker() {
    // Five refused prompts, then a normal one: with the default breaker
    // (five failures open it) the sixth would skip Tier 1 if refusals
    // counted as failures.
    let (gem, or) = (Recorder::default(), Recorder::default());
    let app = {
        let gem = gem.clone();
        Router::new().fallback(post(move |h: HeaderMap, b: Bytes| {
            let gem = gem.clone();
            async move {
                gem.record(&h, &b);
                if gem.count() <= 5 {
                    json_resp(
                        200,
                        json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}}),
                    )
                } else {
                    json_resp(
                        200,
                        json!({"candidates": [{"content": {"parts": [
                        {"inlineData": {"mimeType": "image/png", "data": "R0VN"}}
                    ]}, "finishReason": "STOP"}]}),
                    )
                }
            }
        }))
    };
    let gem_base = spawn(app).await;
    let or_base = spawn(images_upstream(
        or.clone(),
        json!({"created": 1, "data": [{"b64_json": "T1I="}]}),
    ))
    .await;
    let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
    for i in 0..5 {
        let (s, _, body) = h
            .post(
                "/v1/images/generations",
                json!({"model": MODEL, "prompt": "a cat"}),
            )
            .await;
        assert_eq!(s, 400, "{i}: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            error_of(&body)["message"],
            "image request refused by upstream: PROHIBITED_CONTENT"
        );
        assert!(breaker_closed(&h, "gem", MODEL), "{i}");
    }
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body)["data"][0]["b64_json"], "R0VN");
    assert_eq!((gem.count(), or.count()), (6, 0));
}

/// A Gemini upstream answering `status` with a `Retry-After` header.
fn throttled_gemini(rec: Recorder, status: u16, retry_after: &'static str) -> Router {
    Router::new().fallback(post(move |h: HeaderMap, b: Bytes| {
        let rec = rec.clone();
        async move {
            rec.record(&h, &b);
            let mut r = json_resp(
                status,
                json!({"error": {"code": status, "message": "try again later"}}),
            );
            r.headers_mut()
                .insert("retry-after", retry_after.parse().unwrap());
            r
        }
    }))
}

#[tokio::test]
async fn a_transient_failure_then_no_image_stays_unavailable() {
    // A 503 with no retry time, then an image-less Tier 2: the retryable
    // 503, with no hint (nothing says when).
    let (h, gem, or) = two_tier_case(Some(503), json!({"data": []})).await;
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert!(text.contains("try again later"), "{text}");
    assert_eq!((gem.count(), or.count()), (1, 1));
    assert!(hd.get("retry-after").is_none(), "{hd:?}");

    // A 429 that says when: the 503 carries it.
    let (gem, or) = (Recorder::default(), Recorder::default());
    let gem_base = spawn(throttled_gemini(gem.clone(), 429, "7")).await;
    let or_base = spawn(images_upstream(or.clone(), json!({"data": []}))).await;
    let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert_eq!((gem.count(), or.count()), (1, 1));
    assert_eq!(hd["retry-after"], "7", "{hd:?}");
    let ms: i64 = hd["retry-after-ms"].to_str().unwrap().parse().unwrap();
    assert!((6000..=7000).contains(&ms), "{ms}");
}

#[tokio::test]
async fn a_harness_refusal_stops_before_the_next_account() {
    let h = subscription_only(vec![("ag-1", Mode::Refusal), ("ag-2", Mode::Image)]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 400, "{out}");
    assert_eq!(
        out["error"],
        json!({
            "message": "image request refused by upstream: refusal",
            "type": "invalid_request_error",
            "code": "content_policy_violation"
        })
    );
    // The refused turn shows; the second account is untouched.
    assert_eq!(usage_of(&h, "acct:ag-1").0, 1);
    assert_eq!(usage_of(&h, "acct:ag-2").0, 0);
    assert_eq!(image_generation_rows(&h, "acct:ag-2"), 0);
    for id in ["acct:ag-1", "acct:ag-2"] {
        assert!(h.router.locks().get(id, h.router.now()).is_none(), "{id}");
    }
    assert!(!out.to_string().contains("a red fox"), "{out}");
}

#[tokio::test]
async fn harness_no_image_twice_stops_at_the_cap() {
    let h = subscription_only(vec![
        ("ag-1", Mode::TextOnly),
        ("ag-2", Mode::TextOnly),
        ("ag-3", Mode::Image),
    ]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 422, "{out}");
    assert_eq!(out["error"]["code"], "no_image_generated");
    assert_eq!(
        out["error"]["message"],
        "upstream returned no image (end_turn)"
    );
    for id in ["acct:ag-1", "acct:ag-2"] {
        assert_eq!(usage_of(&h, id).0, 1, "{id}");
        assert_eq!(image_generation_rows(&h, id), 1, "{id}");
        assert!(h.router.locks().get(id, h.router.now()).is_none(), "{id}");
    }
    // The third account is never asked.
    assert_eq!(usage_of(&h, "acct:ag-3").0, 0);
    assert_eq!(image_generation_rows(&h, "acct:ag-3"), 0);
}

#[tokio::test]
async fn a_credit_skipped_provider_never_turns_no_image_into_a_credit_503() {
    // Tier 1 answers text only; Tier 2's out-of-credit breaker is open, so
    // it is never tried. Only a no-image answer was seen: the 422, not the
    // retryable credit 503 (a retry would only pay Tier 1 again).
    let reply = json!({"candidates": [{
        "content": {"role": "model", "parts": [{"text": "Here is a description."}]},
        "finishReason": "STOP"
    }]});
    let (h, gem, or, _) = gemini_reply_case(reply).await;
    let cfg = h.state.config.current();
    let p = cfg.api_provider("openrouter").unwrap();
    let model = p.upstream_model(MODEL);
    h.state.pool.record_credit_warning(
        "openrouter",
        CreditWarningKind::Exhausted,
        model,
        "insufficient credit",
        Some(402),
    );
    h.state.pool.trip_credit_breaker(p, model, None);
    assert!(h.state.pool.credit_signal("openrouter", model).is_some());
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        error_of(&body),
        json!({
            "message": "upstream returned no image (STOP)",
            "type": "invalid_request_error",
            "code": "no_image_generated"
        })
    );
    assert!(hd.get("retry-after").is_none(), "{hd:?}");
    assert!(hd.get("retry-after-ms").is_none(), "{hd:?}");
    assert_eq!((gem.count(), or.count()), (1, 0));
}

/// Gemini, then OpenRouter, then a third OpenAI-style provider, as three
/// tiers.
fn three_tier_cfg(gem: &str, openrouter: &str, third: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{gem}"
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{openrouter}"
        model_aliases = {{ "{MODEL}" = "google/{MODEL}" }}
        [[api_providers]]
        id = "third"
        dialect = "openai_chat"
        base_url = "{third}"
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["third"] }}
        "#
    )
}

#[tokio::test]
async fn the_no_image_cap_spans_tiers() {
    // One no-image answer in Tier 1 and one in Tier 2 reach the cap: the
    // third tier, which would serve an image, is never paid.
    let (gem, or, third) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let gem_base = spawn(strict_gemini_with(
        gem.clone(),
        Arc::default(),
        json!({"candidates": [{
            "content": {"role": "model", "parts": [{"text": "A cat, described."}]},
            "finishReason": "STOP"
        }]}),
    ))
    .await;
    let or_base = spawn(images_upstream(or.clone(), json!({"data": []}))).await;
    let third_base = spawn(images_upstream(
        third.clone(),
        json!({"created": 1, "data": [{"b64_json": "VEhJUkQ="}]}),
    ))
    .await;
    let h = Harness::new(&three_tier_cfg(&gem_base, &or_base, &third_base));
    let (s, hd, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(error_of(&body)["code"], "no_image_generated");
    // The last image-less answer's reason.
    assert_eq!(
        error_of(&body)["message"],
        "upstream returned no image (empty)"
    );
    assert!(hd.get("retry-after").is_none(), "{hd:?}");
    assert_eq!((gem.count(), or.count(), third.count()), (1, 1, 0));
    let cfg = h.state.config.current();
    for p in ["gem", "openrouter"] {
        let model = cfg.api_provider(p).unwrap().upstream_model(MODEL);
        assert!(breaker_closed(&h, p, model), "{p}");
    }
}

#[tokio::test]
async fn a_cancelled_harness_turn_is_a_failure_not_a_no_image() {
    // Two cancelled turns do not reach the no-image cap: the third account
    // is still asked and serves.
    let h = subscription_only(vec![
        ("ag-1", Mode::Cancelled),
        ("ag-2", Mode::Cancelled),
        ("ag-3", Mode::Image),
    ]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 200, "{out}");
    assert_eq!(out["data"][0]["b64_json"], "UklGRg==");
    for id in ["acct:ag-1", "acct:ag-2"] {
        assert_eq!(image_generation_rows(&h, id), 1, "{id}");
        assert!(h.router.locks().get(id, h.router.now()).is_none(), "{id}");
    }

    // Nothing else answers: the retryable 503, not the 422.
    let h = subscription_only(vec![("ag-1", Mode::Cancelled)]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 503, "{out}");
    assert!(out.to_string().contains("cancelled"), "{out}");
    assert_ne!(out["error"]["code"], "no_image_generated", "{out}");

    // A cancelled turn after a no-image one: still transient, so 503.
    let h = subscription_only(vec![("ag-1", Mode::TextOnly), ("ag-2", Mode::Cancelled)]);
    let (s, out) = generate(&h).await;
    assert_eq!(s, 503, "{out}");
}

/// The 2xx error envelope OpenRouter sends when its provider failed.
fn openrouter_envelope() -> Value {
    json!({"error": {"code": 502, "message": "Provider returned error"}})
}

/// `cfg` (one `[[api_providers]]` block before `[[models]]`) with that
/// provider's breaker opening on its first failure.
fn single_breaker_after_one_failure(cfg: &str) -> String {
    let out = cfg.replacen(
        "\n        [[models]]",
        "\n        [api_providers.breaker]\n        failure_threshold = 1\n        [[models]]",
        1,
    );
    assert!(out.contains("failure_threshold = 1"), "{out}");
    out
}

#[tokio::test]
async fn a_2xx_error_envelope_is_an_upstream_failure_not_no_image() {
    let rec = Recorder::default();
    let base = spawn(images_upstream(rec.clone(), openrouter_envelope())).await;
    let h = Harness::new(&single_breaker_after_one_failure(&openrouter_cfg(&base)));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert_ne!(error_of(&body)["code"], "no_image_generated", "{text}");
    assert!(text.contains("Provider returned error"), "{text}");
    assert_eq!(rec.count(), 1);
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.target.as_deref() == Some("api:openrouter")
                && e.message == "Provider returned error"),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|e| e.message.contains("no image")),
        "{errors:?}"
    );
    // A failure, so the breaker opens (threshold 1).
    assert!(!breaker_closed(
        &h,
        "openrouter",
        &format!("google/{MODEL}")
    ));
}

#[tokio::test]
async fn a_2xx_error_envelope_takes_no_no_image_cap_slot() {
    let stop = json!({"candidates": [{
        "content": {"role": "model", "parts": [{"text": "A cat, described."}]},
        "finishReason": "STOP"
    }]});
    // Gemini answers without an image (one cap slot), OpenRouter with an
    // error envelope (none): the third tier is still asked and serves.
    let (gem, or, third) = (
        Recorder::default(),
        Recorder::default(),
        Recorder::default(),
    );
    let gem_base = spawn(strict_gemini_with(
        gem.clone(),
        Arc::default(),
        stop.clone(),
    ))
    .await;
    let or_base = spawn(images_upstream(or.clone(), openrouter_envelope())).await;
    let ok = json!({"created": 1, "data": [{"b64_json": "VEhJUkQ="}]});
    let third_base = spawn(images_upstream(third.clone(), ok.clone())).await;
    let h = Harness::new(&three_tier_cfg(&gem_base, &or_base, &third_base));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body), ok);
    assert_eq!((gem.count(), or.count(), third.count()), (1, 1, 1));

    // With no third tier, the failure after a no-image answer is transient:
    // the retryable 503, not the 422.
    let (gem, or) = (Recorder::default(), Recorder::default());
    let gem_base = spawn(strict_gemini_with(gem.clone(), Arc::default(), stop)).await;
    let or_base = spawn(images_upstream(or.clone(), openrouter_envelope())).await;
    let h = Harness::new(&gemini_then_openrouter_cfg(&gem_base, &or_base));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(s, 503, "{text}");
    assert_ne!(error_of(&body)["code"], "no_image_generated", "{text}");
    assert!(text.contains("Provider returned error"), "{text}");
    assert_eq!((gem.count(), or.count()), (1, 1));
}

#[tokio::test]
async fn a_gemini_2xx_error_is_an_upstream_failure() {
    let reply = json!({"error": {
        "code": 500,
        "status": "INTERNAL",
        "message": "An internal error has occurred."
    }});
    let (h, gem, or, base) = gemini_reply_case_with(reply, "failure_threshold = 1").await;
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(body_json(&body)["data"][0]["b64_json"], "T1I=");
    assert_eq!((gem.count(), or.count()), (1, 1));
    let errors = h.db.recent_errors(10).unwrap();
    assert!(
        errors.iter().any(|e| e.target.as_deref() == Some("api:gem")
            && e.message == "INTERNAL: An internal error has occurred."),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|e| e.message.contains("no image")),
        "{errors:?}"
    );
    let model = h
        .state
        .config
        .current()
        .api_provider("gem")
        .unwrap()
        .upstream_model(MODEL)
        .to_string();
    assert!(!breaker_closed(&h, "gem", &model));
    assert_redacted(&h, &body, &base, "a cat");
}

#[tokio::test]
async fn a_2xx_content_policy_envelope_is_the_refusal_400() {
    let rec = Recorder::default();
    let envelope = json!({"error": {
        "message": "Your request was rejected by the safety system.",
        "type": "invalid_request_error",
        "code": "content_policy_violation"
    }});
    let (rb, rc) = (Recorder::default(), Recorder::default());
    let a = spawn(images_upstream(rec.clone(), envelope)).await;
    let ok = json!({"created": 1, "data": [{"b64_json": "QQ=="}]});
    let b = spawn(images_upstream(rb.clone(), ok.clone())).await;
    let c = spawn(images_upstream(rc.clone(), ok)).await;
    let h = Harness::new(&breaker_after_one_failure(&three_provider_cfg(&a, &b, &c)));
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    assert_eq!(s, 400, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        error_of(&body),
        json!({
            "message": "Your request was rejected by the safety system.",
            "type": "invalid_request_error",
            "code": "content_policy_violation"
        })
    );
    assert_eq!((rec.count(), rb.count(), rc.count()), (1, 0, 0));
    // A refusal says nothing about the provider's health.
    assert!(breaker_closed(&h, "pa", MODEL));
}

/// The every-target-failed `503`'s `last error:` names no provider, upstream
/// model, email or project id, and keeps the model the client asked for;
/// each attempt's error-log row keeps the upstream text whole.
#[tokio::test]
async fn the_every_target_failed_tail_names_no_image_target() {
    const PROVIDERS: [&str; 2] = ["img-east-7", "img-west-9"];
    const NAME: &str = "Acme Pixel Relay";
    const UPSTREAM_MODEL: &str = "nb3-upstream-x";
    let mut toml = String::new();
    for id in PROVIDERS {
        let reply = json!({"error": {"message": format!(
            "{id} ({NAME}) failed {MODEL} as {UPSTREAM_MODEL} for ops@pixel.example.com \
             in projects/example-proj-42x"
        )}});
        let base = spawn(images_upstream_status(Recorder::default(), 500, reply)).await;
        toml.push_str(&format!(
            r#"
            [[api_providers]]
            id = "{id}"
            name = "{NAME}"
            dialect = "openai_chat"
            base_url = "{base}"
            model_aliases = {{ "{MODEL}" = "{UPSTREAM_MODEL}" }}
            "#
        ));
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "api_provider_pool", providers = ["{}", "{}"] }}
        "#,
        PROVIDERS[0], PROVIDERS[1]
    ));
    let h = Harness::new(&toml);
    let (s, _, body) = h
        .post(
            "/v1/images/generations",
            json!({"model": MODEL, "prompt": "a cat"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 503, "{text}");
    let msg = error_of(&body)["message"].as_str().unwrap().to_string();
    assert!(
        msg.starts_with("every target failed; last error: "),
        "{msg}"
    );
    assert!(
        msg.contains(&format!("failed {MODEL} as [redacted]")),
        "the requested model stays: {msg}"
    );
    for private in [
        PROVIDERS[0],
        PROVIDERS[1],
        NAME,
        UPSTREAM_MODEL,
        "ops@pixel",
        "example-proj",
        "127.0.0.1",
        "api:",
    ] {
        assert!(!text.contains(private), "leaked `{private}`: {text}");
    }
    let rows = h.db.recent_errors(100).unwrap();
    for id in PROVIDERS {
        let row = rows
            .iter()
            .find(|r| r.message.contains(&format!("{id} ({NAME})")))
            .unwrap_or_else(|| panic!("{id}: {rows:?}"));
        assert!(row.message.contains("example-proj-42x"), "{row:?}");
    }
}

/// A paid image's row carries the tokens its reply reports; it is still
/// priced per image alone, on the ledger and on the caller key's spend.
#[tokio::test]
async fn a_delivered_api_image_records_its_tokens_and_costs_the_same() {
    let png = json!({"inlineData": {"mimeType": "image/png", "data": "AAAA"}});
    let gemini = |usage: Value| {
        let mut v = json!({"candidates": [{"finishReason": "STOP",
            "content": {"role": "model", "parts": [png.clone()]}}]});
        if !usage.is_null() {
            v["usageMetadata"] = usage;
        }
        v
    };
    let openai = |usage: Value| {
        let mut v = json!({"created": 1, "data": [{"b64_json": "AAAA"}]});
        if !usage.is_null() {
            v["usage"] = usage;
        }
        v
    };
    for (dialect, reply, want) in [
        (
            "gemini_native",
            gemini(
                json!({"promptTokenCount": 1000, "candidatesTokenCount": 1290,
                          "thoughtsTokenCount": 10}),
            ),
            (1000, 1300),
        ),
        ("gemini_native", gemini(Value::Null), (0, 0)),
        (
            "openai_chat",
            openai(json!({"input_tokens": 50, "output_tokens": 4160})),
            (50, 4160),
        ),
        (
            "openai_chat",
            openai(json!({"prompt_tokens": 7, "completion_tokens": 9})),
            (7, 9),
        ),
        ("openai_chat", openai(Value::Null), (0, 0)),
    ] {
        let what = format!("{dialect}: {reply}");
        let rec = Recorder::default();
        let upstream = if dialect == "gemini_native" {
            strict_gemini_with(rec.clone(), Arc::default(), reply)
        } else {
            images_upstream(rec.clone(), reply)
        };
        let base = spawn(upstream).await;
        let h = Harness::new(&format!(
            r#"
            [[api_providers]]
            id = "paid"
            dialect = "{dialect}"
            base_url = "{base}"
            [api_providers.pricing]
            input_per_mtok = 2.0
            output_per_mtok = 30.0
            per_image = 0.1
            [[models]]
            model = "{MODEL}"
            image_generation = true
            [[models.tiers]]
            target = {{ kind = "api_provider_pool", providers = ["paid"] }}
            "#
        ));
        h.add_key("paid", "paid-test-key-0001");
        let (key, _) =
            h.db.create_api_key(&pill_router_core::storage::NewApiKey {
                name: "ci".into(),
                allowed_models: vec![MODEL.into()],
                ..Default::default()
            })
            .unwrap();
        let caller = pill_router_core::CallerIdentity {
            api_key_id: Some(key.id.clone()),
            allowed_models: key.allowed_models.clone(),
            private: false,
        };
        let app = h.app.clone().layer(axum::Extension(caller));
        let req = axum::http::Request::post("/v1/images/generations")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({"model": MODEL, "prompt": "a cat"}).to_string(),
            ))
            .unwrap();
        let (s, _, body) = send(app, req).await;
        assert_eq!(s, 200, "{what}: {}", String::from_utf8_lossy(&body));
        assert_eq!(rec.count(), 1, "{what}");
        let since = chrono::Utc::now() - chrono::Duration::hours(1);
        let rows = h.db.usage_since(since).unwrap();
        assert_eq!(rows.len(), 1, "{what}: {rows:?}");
        let row = &rows[0];
        assert_eq!(
            (row.target.as_str(), row.requests),
            ("api:paid", 1),
            "{what}"
        );
        assert_eq!((row.input_tokens, row.output_tokens), want, "{what}");
        assert_eq!(
            (
                row.reasoning_tokens,
                row.cache_read_tokens,
                row.cache_write_tokens
            ),
            (0, 0, 0),
            "{what}"
        );
        for usd in [
            row.actual_api_usd,
            row.api_equiv_usd,
            h.db.list_api_keys().unwrap()[0].spent_usd,
        ] {
            assert!((usd - 0.1).abs() < 1e-9, "{what}: {usd}");
        }
    }
}

/// Absurd counts from a provider are saved as 0 and never spoil the hour's
/// row, whose sum would not fit a database integer; the money is kept.
#[tokio::test]
async fn delivered_images_with_absurd_token_counts_leave_the_ledger_readable() {
    let rec = Recorder::default();
    let reply = json!({"created": 1, "data": [{"b64_json": "AAAA"}],
        "usage": {"input_tokens": 50, "output_tokens": 5_000_000_000_000_000_000_u64}});
    let base = spawn(images_upstream(rec.clone(), reply)).await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "paid"
        dialect = "openai_chat"
        base_url = "{base}"
        [api_providers.pricing]
        per_image = 0.1
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["paid"] }}
        "#
    ));
    for _ in 0..2 {
        let (s, out) = generate_n(&h, None).await;
        assert_eq!(s, 200, "{out}");
    }
    assert_eq!(rec.count(), 2);
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let rows =
        h.db.usage_since(since)
            .expect("the ledger must be readable");
    let sum = |f: fn(&UsageRollup) -> u64| rows.iter().map(f).sum::<u64>();
    assert_eq!(sum(|r| r.requests), 2, "{rows:?}");
    assert_eq!(sum(|r| r.input_tokens), 100, "{rows:?}");
    assert_eq!(sum(|r| r.output_tokens), 0, "{rows:?}");
    let paid: f64 = rows.iter().map(|r| r.actual_api_usd).sum();
    assert!((paid - 0.2).abs() < 1e-9, "{rows:?}");
}
