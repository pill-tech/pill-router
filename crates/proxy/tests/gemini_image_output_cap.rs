//! A Gemini-native translation for a route with `image_generation = true`
//! sends no `generationConfig.maxOutputTokens`: Nano Banana 3 refuses it
//! with `400 max_output_tokens is not supported for this model.` (as
//! `/v1/images` never sends one). Other routes and dialects keep the cap.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use axum::routing::post;
use common::*;
use serde_json::{Value, json};

const IMAGE_MODEL: &str = "gemini-nano-banana-3";
const TEXT_MODEL: &str = "gemini-text-model";

/// A Gemini `generateContent` upstream that, like Google for an image
/// model, refuses any `maxOutputTokens` sent to [`IMAGE_MODEL`]; every
/// other request gets a short text answer.
fn gemini_upstream(rec: Recorder) -> Router {
    Router::new().fallback(post(move |uri: Uri, h: HeaderMap, b: Bytes| {
        let rec = rec.clone();
        async move {
            rec.record(&h, &b);
            let body: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            let capped = body.pointer("/generationConfig/maxOutputTokens").is_some();
            if capped && uri.path().contains(IMAGE_MODEL) {
                return json_resp(
                    400,
                    json!({"error": {
                        "code": 400,
                        "message": "max_output_tokens is not supported for this model.",
                        "status": "INVALID_ARGUMENT"
                    }}),
                );
            }
            json_resp(
                200,
                json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": "ok"}]},
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1}
                }),
            )
        }
    }))
}

/// One gemini_native provider behind an image route and a text route.
fn gemini_cfg(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{base}"
        [[models]]
        model = "{IMAGE_MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        [[models]]
        model = "{TEXT_MODEL}"
        image_generation = false
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        "#
    )
}

async fn gemini_case() -> (Harness, Recorder) {
    let rec = Recorder::default();
    let base = spawn(gemini_upstream(rec.clone())).await;
    let h = Harness::new(&gemini_cfg(&base));
    h.add_key("gem", "gem-test-key-0001");
    (h, rec)
}

#[tokio::test]
async fn chat_max_tokens_is_not_sent_to_a_gemini_image_route() {
    let (h, rec) = gemini_case().await;
    let (s, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({
                "model": IMAGE_MODEL, "max_tokens": 64, "temperature": 0.5,
                "messages": [{"role": "user", "content": "draw a lighthouse"}]
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let sent = rec.last_body();
    // Only the cap goes: the rest of generationConfig stays.
    assert_eq!(
        sent["generationConfig"],
        json!({"temperature": 0.5}),
        "{sent}"
    );
    assert_eq!(
        sent["contents"],
        json!([{"role": "user", "parts": [{"text": "draw a lighthouse"}]}])
    );
}

#[tokio::test]
async fn chat_max_completion_tokens_is_not_sent_to_a_gemini_image_route() {
    let (h, rec) = gemini_case().await;
    let (s, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({
                "model": IMAGE_MODEL, "max_completion_tokens": 64,
                "messages": [{"role": "user", "content": "draw a lighthouse"}]
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    let sent = rec.last_body();
    // A config holding only the cap is left out entirely.
    assert!(sent.get("generationConfig").is_none(), "{sent}");
}

#[tokio::test]
async fn responses_max_output_tokens_is_not_sent_to_a_gemini_image_route() {
    let (h, rec) = gemini_case().await;
    let (s, _, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": IMAGE_MODEL, "max_output_tokens": 64,
                "input": "draw a lighthouse"
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let sent = rec.last_body();
    assert!(sent.get("generationConfig").is_none(), "{sent}");
    assert_eq!(
        sent["contents"],
        json!([{"role": "user", "parts": [{"text": "draw a lighthouse"}]}])
    );
}

#[tokio::test]
async fn anthropic_max_tokens_is_not_sent_to_a_gemini_image_route() {
    let (h, rec) = gemini_case().await;
    let (s, _, body) = h
        .post(
            "/v1/messages",
            json!({
                "model": IMAGE_MODEL, "max_tokens": 64,
                "messages": [{"role": "user", "content": "draw a lighthouse"}]
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    let sent = rec.last_body();
    assert!(
        sent.pointer("/generationConfig/maxOutputTokens").is_none(),
        "{sent}"
    );
}

#[tokio::test]
async fn a_non_image_gemini_route_still_gets_the_cap() {
    let (h, rec) = gemini_case().await;
    let (s, _, body) = h
        .post(
            "/v1/chat/completions",
            json!({
                "model": TEXT_MODEL, "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        rec.last_body()["generationConfig"],
        json!({"maxOutputTokens": 64})
    );
    let (s, _, body) = h
        .post(
            "/v1/responses",
            json!({"model": TEXT_MODEL, "max_output_tokens": 64, "input": "hi"}),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        rec.last_body()["generationConfig"],
        json!({"maxOutputTokens": 64})
    );
}

/// The image route's non-Gemini tier (an OpenRouter-style chat provider)
/// gets the client's body as sent, its cap included: only the Gemini
/// translation drops it.
#[tokio::test]
async fn a_passthrough_target_on_the_image_route_keeps_the_body() {
    let rec = Recorder::default();
    let base = spawn(Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(
                    200,
                    json!({
                        "id": "chatcmpl-1", "object": "chat.completion", "created": 1,
                        "model": IMAGE_MODEL,
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "ok"}}]
                    }),
                )
            }
        }
    })))
    .await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{base}"
        [[models]]
        model = "{IMAGE_MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        "#
    ));
    h.add_key("openrouter", "sk-or-test-0001");
    let client = json!({
        "model": IMAGE_MODEL, "max_tokens": 64, "temperature": 0.5,
        "messages": [{"role": "user", "content": "draw a lighthouse"}]
    });
    let (s, _, body) = h.post("/v1/chat/completions", client.clone()).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(rec.count(), 1);
    assert_eq!(rec.last_body(), client);
}

/// The production shape: an image route whose Tier 1 is gemini_native and
/// whose Tier 2 is an OpenRouter-style chat provider. A Responses client
/// reaches both by translation. Tier 1 (a retryable 503 here) gets no
/// `maxOutputTokens`; Tier 2 still gets the client's cap as `max_tokens`.
#[tokio::test]
async fn two_tier_image_route_drops_the_cap_only_on_the_gemini_tier() {
    let gem = Recorder::default();
    let gem_base = spawn(Router::new().fallback(post({
        let rec = gem.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(
                    503,
                    json!({"error": {
                        "code": 503,
                        "message": "The model is overloaded. Please try again later.",
                        "status": "UNAVAILABLE"
                    }}),
                )
            }
        }
    })))
    .await;
    let chat = Recorder::default();
    let chat_base = spawn(Router::new().fallback(post({
        let rec = chat.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                json_resp(
                    200,
                    json!({
                        "id": "chatcmpl-1", "object": "chat.completion", "created": 1,
                        "model": IMAGE_MODEL,
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "ok"}}],
                        "usage": {"prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4}
                    }),
                )
            }
        }
    })))
    .await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "gem"
        dialect = "gemini_native"
        base_url = "{gem_base}"
        [[api_providers]]
        id = "openrouter"
        dialect = "openai_chat"
        base_url = "{chat_base}"
        [[models]]
        model = "{IMAGE_MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["gem"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["openrouter"] }}
        "#
    ));
    h.add_key("gem", "gem-test-key-0001");
    h.add_key("openrouter", "sk-or-test-0001");
    let (s, _, body) = h
        .post(
            "/v1/responses",
            json!({
                "model": IMAGE_MODEL, "max_output_tokens": 64,
                "input": "draw a lighthouse"
            }),
        )
        .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    // Tier 1 was tried, and no attempt carried the cap.
    assert!(gem.count() >= 1);
    for sent in gem.bodies.lock().clone() {
        assert!(
            sent.pointer("/generationConfig/maxOutputTokens").is_none(),
            "{sent}"
        );
        assert_eq!(
            sent["contents"],
            json!([{"role": "user", "parts": [{"text": "draw a lighthouse"}]}])
        );
    }
    // Tier 2 is a translation (Responses → chat), and it keeps the cap.
    assert_eq!(chat.count(), 1);
    let sent = chat.last_body();
    assert_eq!(sent["max_tokens"], 64, "{sent}");
    assert!(sent.get("max_output_tokens").is_none(), "{sent}");
    assert!(sent.get("input").is_none(), "{sent}");
}
