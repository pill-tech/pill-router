//! Spending counts what a provider streamed even when no usage report came,
//! and requests in flight count against their API key's monthly cap.

mod common;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::{Extension, Router};
use common::*;
use futures::StreamExt;
use http_body_util::BodyExt;
use pill_router_core::CallerIdentity;
use pill_router_core::storage::NewApiKey;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const MODEL: &str = "test-model";

/// One provider at $1 per input token, $2 per output token and $1 per image.
fn paid(dialect: &str, base: &str) -> Harness {
    Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "paid"
        dialect = "{dialect}"
        base_url = "{base}"
        [api_providers.pricing]
        input_per_mtok = 1000000.0
        output_per_mtok = 2000000.0
        per_image = 1.0
        [[models]]
        model = "{MODEL}"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["paid"] }}
        "#
    ))
}

/// The proxy as a new API key with this monthly cap sees it.
fn as_key(h: &Harness, monthly_cap_usd: Option<f64>) -> Router {
    let (key, _) =
        h.db.create_api_key(&NewApiKey {
            name: "ci".into(),
            monthly_cap_usd,
            ..Default::default()
        })
        .unwrap();
    h.app.clone().layer(Extension(CallerIdentity {
        api_key_id: Some(key.id),
        allowed_models: vec![],
        private: false,
    }))
}

/// An upstream that streams `frames` and then ends or stays open.
async fn upstream(rec: Recorder, frames: String, stays_open: bool) -> String {
    spawn(Router::new().fallback(move |h: HeaderMap, b: Bytes| {
        let (rec, frames) = (rec.clone(), frames.clone());
        async move {
            rec.record(&h, &b);
            let head = futures::stream::once(async move { Ok::<_, std::io::Error>(frames) });
            let body = if stays_open {
                Body::from_stream(head.chain(futures::stream::pending()))
            } else {
                Body::from_stream(head)
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(body)
                .unwrap()
        }
    }))
    .await
}

fn data(frames: &[Value]) -> String {
    frames.iter().map(|f| format!("data: {f}\n\n")).collect()
}

fn chat_chunk(delta: Value, finish: Value) -> Value {
    json!({"id": "c", "object": "chat.completion.chunk", "model": MODEL,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
}

fn chat_half() -> Value {
    chat_chunk(json!({"role": "assistant", "content": "half"}), Value::Null)
}

fn anthropic_half() -> String {
    data(&[
        json!({"type": "message_start", "message": {"id": "m", "model": MODEL, "usage": {"input_tokens": 3}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "half"}}),
    ])
}

fn responses_half() -> String {
    data(&[
        json!({"type": "response.created", "sequence_number": 0,
            "response": {"id": "r", "model": MODEL, "output": []}}),
        json!({"type": "response.output_text.delta", "sequence_number": 1,
            "item_id": "i", "output_index": 0, "content_index": 0, "delta": "half"}),
    ])
}

fn prompt(path: &str) -> Value {
    let turn = json!([{"role": "user", "content": "x"}]);
    let input = if path == "/v1/responses" {
        "input"
    } else {
        "messages"
    };
    json!({"model": MODEL, "max_tokens": 8, "stream": true, input: turn})
}

async fn call(app: &Router, path: &str, body: &Value) -> Response {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

/// Reads until the text "half" has come, then hangs up.
async fn read_half(resp: Response) {
    let mut body = resp.into_body();
    let mut seen = String::new();
    while !seen.contains("half") {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame());
        let frame = frame.await.expect("frame").unwrap().unwrap();
        seen.push_str(&String::from_utf8_lossy(frame.data_ref().unwrap()));
    }
}

/// Asserts what the provider and the first key are charged so far.
fn assert_spent(h: &Harness, want: f64, what: &str) {
    assert_eq!(h.state.pool.spend_today("paid"), want, "provider, {what}");
    let key = &h.db.list_api_keys().unwrap()[0];
    assert_eq!(key.spent_usd, want, "key, {what}");
}

#[tokio::test]
async fn a_reply_the_client_leaves_early_is_charged() {
    let chat = data(&[chat_half()]);
    for (dialect, path, frames, reported_input) in [
        ("openai_chat", "/v1/chat/completions", chat.clone(), None),
        ("openai_responses", "/v1/responses", responses_half(), None),
        (
            "anthropic_messages",
            "/v1/messages",
            anthropic_half(),
            Some(3),
        ),
        // Translated.
        ("openai_chat", "/v1/messages", chat, None),
    ] {
        let base = upstream(Recorder::default(), frames, true).await;
        let h = paid(dialect, &base);
        let app = as_key(&h, Some(1000.0));
        let body = prompt(path);
        let resp = call(&app, path, &body).await;
        assert_eq!(resp.status(), 200, "{dialect} {path}");
        read_half(resp).await;
        // "half" is one output token.
        let input = reported_input.unwrap_or(body.to_string().len() / 4);
        assert_spent(&h, input as f64 + 2.0, &format!("{dialect} {path}"));
    }
}

#[tokio::test]
async fn text_after_the_last_usage_report_is_added_to_it() {
    let mut reported = chat_half();
    reported["usage"] = json!({"prompt_tokens": 5, "completion_tokens": 7});
    let frames = data(&[
        reported,
        chat_chunk(json!({"content": "12345678half"}), Value::Null),
    ]);
    let base = upstream(Recorder::default(), frames, true).await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1000.0));
    let resp = call(
        &app,
        "/v1/chat/completions",
        &prompt("/v1/chat/completions"),
    )
    .await;
    let mut body = resp.into_body();
    let mut seen = String::new();
    while !seen.contains("12345678half") {
        let frame = body.frame().await.unwrap().unwrap();
        seen.push_str(&String::from_utf8_lossy(frame.data_ref().unwrap()));
    }
    drop(body);
    assert_spent(&h, 5.0 + 2.0 * (7.0 + 3.0), "after a report");
}

#[tokio::test]
async fn a_finished_reply_is_charged_as_reported_else_estimated() {
    let done = chat_chunk(json!({}), json!("stop"));
    let usage = json!({"id": "c", "object": "chat.completion.chunk", "model": MODEL, "choices": [],
        "usage": {"prompt_tokens": 5, "completion_tokens": 7}});
    let path = "/v1/chat/completions";
    // Without a report: "half" and the request's own size.
    let estimate = (prompt(path).to_string().len() / 4) as f64 + 2.0;
    for (frames, want) in [
        (data(&[chat_half(), done.clone(), usage]), 5.0 + 2.0 * 7.0),
        (data(&[chat_half(), done]), estimate),
    ] {
        let base = upstream(Recorder::default(), frames + "data: [DONE]\n\n", false).await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        let resp = call(&app, path, &prompt(path)).await;
        assert_eq!(resp.status(), 200);
        resp.into_body().collect().await.unwrap();
        assert_spent(&h, want, "read to the end");
    }
}

#[tokio::test]
async fn requests_in_flight_count_against_the_key_cap() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), anthropic_half(), true).await;
    let h = paid("anthropic_messages", &base);
    let path = "/v1/messages";
    let body = prompt(path);
    // Room for one request (its input and 8 output tokens), not for two.
    let one = (body.to_string().len() / 4) as f64 + 16.0;
    let app = as_key(&h, Some(one * 1.5));

    let first = call(&app, path, &body).await;
    assert_eq!(first.status(), 200);
    let second = call(&app, path, &body).await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    let answer = second.into_body().collect().await.unwrap().to_bytes();
    let answer: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(answer["error"]["type"], "budget_exceeded", "{answer}");
    assert_eq!(rec.count(), 1);

    // Neither a key without a cap nor another capped key is held to it.
    for cap in [None, Some(one)] {
        assert_eq!(call(&as_key(&h, cap), path, &body).await.status(), 200);
    }

    // The hold ends with the request.
    read_half(first).await;
    assert_eq!(call(&app, path, &body).await.status(), 200);
}

#[tokio::test]
async fn many_requests_at_once_stay_within_the_key_cap() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), anthropic_half(), true).await;
    let h = paid("anthropic_messages", &base);
    let path = "/v1/messages";
    let body = prompt(path);
    let one = (body.to_string().len() / 4) as f64 + 16.0;
    let app = as_key(&h, Some(one * 3.5));
    let replies = futures::future::join_all((0..40).map(|_| {
        let (app, body) = (app.clone(), body.clone());
        tokio::spawn(async move { call(&app, path, &body).await })
    }))
    .await;
    let served = replies
        .iter()
        .filter(|r| r.as_ref().unwrap().status() == 200)
        .count();
    assert_eq!((served, rec.count()), (3, 3));
}

#[tokio::test]
async fn a_search_over_the_key_cap_is_unavailable() {
    let rec = Recorder::default();
    let base = upstream(rec.clone(), responses_half(), true).await;
    let h = paid("openai_responses", &base);
    let app = as_key(&h, Some(50.0));
    let _first = call(&app, "/v1/responses", &prompt("/v1/responses")).await;
    let query = json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]}});
    let resp = call(&app, "/v1/alpha/search", &query).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()["x-pill-router-error"], "no_capacity");
    assert_eq!(rec.count(), 1);
}

#[tokio::test]
async fn images_in_flight_count_against_the_key_cap() {
    let rec = Recorder::default();
    let gate = Arc::new(Semaphore::new(0));
    let base = spawn(Router::new().fallback({
        let (rec, gate) = (rec.clone(), gate.clone());
        move |h: HeaderMap, b: Bytes| {
            let (rec, gate) = (rec.clone(), gate.clone());
            async move {
                rec.record(&h, &b);
                gate.acquire().await.unwrap().forget();
                json_resp(200, json!({"created": 1, "data": [{"b64_json": "aW1n"}]}))
            }
        }
    }))
    .await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1.5));
    let path = "/v1/images/generations";
    let body = json!({"model": MODEL, "prompt": "x"});
    let first = tokio::spawn({
        let (app, body) = (app.clone(), body.clone());
        async move { call(&app, path, &body).await.status() }
    });
    while rec.count() == 0 {
        tokio::task::yield_now().await;
    }
    let limit = std::time::Duration::from_secs(5);
    let second = tokio::time::timeout(limit, call(&app, path, &body)).await;
    let second = second.expect("sent upstream").status();
    assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
    gate.add_permits(2);
    assert_eq!(first.await.unwrap(), 200);
    assert_spent(&h, 1.0, "one image");
    assert_eq!(call(&app, path, &body).await.status(), 200);
}
