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
use pill_router_core::usage::UsageRecord;
use pill_router_proxy::BreakerState;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const MODEL: &str = "test-model";

/// One provider at $1 per input token, $2 per output token and $1 per image.
fn paid(dialect: &str, base: &str) -> Harness {
    priced(dialect, base, [1e6, 2e6, 1.0])
}

/// One provider at `[input, output]` USD per million tokens and per image.
fn priced(dialect: &str, base: &str, prices: [f64; 3]) -> Harness {
    priced_with(dialect, base, prices, "{}")
}

/// [`priced`], with these `transforms`.
fn priced_with(
    dialect: &str,
    base: &str,
    [input, output, image]: [f64; 3],
    transforms: &str,
) -> Harness {
    Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "paid"
        dialect = "{dialect}"
        base_url = "{base}"
        transforms = {transforms}
        [api_providers.pricing]
        input_per_mtok = {input:?}
        output_per_mtok = {output:?}
        per_image = {image:?}
        [[models]]
        model = "{MODEL}"
        image_generation = true
        input_modalities = ["text", "image", "file"]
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
    let (input, limit) = if path == "/v1/responses" {
        ("input", "max_output_tokens")
    } else {
        ("messages", "max_tokens")
    };
    json!({"model": MODEL, limit: 8, "stream": true, input: turn})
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

/// How many of 20 requests sent at once with `body` are served, and reach
/// the provider, under a cap with room for three and a half of `one` each.
async fn served_at_once(h: &Harness, rec: &Recorder, path: &str, body: &Value, one: f64) -> usize {
    let before = rec.count();
    let app = as_key(h, Some(one * 3.5));
    let replies = futures::future::join_all((0..20).map(|_| {
        let (app, body, path) = (app.clone(), body.clone(), path.to_string());
        tokio::spawn(async move { call(&app, &path, &body).await })
    }))
    .await;
    let served = replies
        .iter()
        .filter(|r| r.as_ref().unwrap().status() == 200)
        .count();
    assert_eq!(rec.count() - before, served, "{path}");
    served
}

/// A text file of 90,000 bytes in a part of `path`'s client, and the size of
/// a request with it when the file counts as decoded.
fn text_file_request(path: &str) -> (Value, usize) {
    let data = "QUJD".repeat(30_000);
    let url = format!("data:text/plain;base64,{data}");
    let (input, part) = match path {
        "/v1/responses" => ("input", json!({"type": "input_file", "file_data": url})),
        CHAT => (
            "messages",
            json!({"type": "file", "file": {"file_data": url}}),
        ),
        _ => (
            "messages",
            json!({"type": "document",
                "source": {"type": "base64", "media_type": "text/plain", "data": data}}),
        ),
    };
    let mut body = prompt(path);
    body[input][0]["content"] = json!([part]);
    let size = body.to_string().len() - data.len() + 90_000;
    (body, size)
}

const FILE_CLIENTS: [(&str, &str); 3] = [
    ("openai_chat", CHAT),
    ("openai_responses", "/v1/responses"),
    ("anthropic_messages", "/v1/messages"),
];

#[tokio::test]
async fn text_files_sent_at_once_stay_within_the_key_cap() {
    for (dialect, path) in FILE_CLIENTS {
        let rec = Recorder::default();
        let frames = match path {
            "/v1/responses" => responses_half(),
            CHAT => data(&[chat_half()]),
            _ => anthropic_half(),
        };
        let base = upstream(rec.clone(), frames, true).await;
        let h = paid(dialect, &base);
        let (body, size) = text_file_request(path);
        // Its input and 8 output tokens.
        let one = (size / 4) as f64 + 16.0;
        let served = served_at_once(&h, &rec, path, &body, one).await;
        assert_eq!(served, 3, "{path}");
    }
}

#[tokio::test]
async fn a_text_file_the_client_leaves_waiting_is_charged_as_decoded() {
    for (dialect, path) in FILE_CLIENTS {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = paid(dialect, &base);
        let app = as_key(&h, Some(1e9));
        let (body, size) = text_file_request(path);
        leave_when(&app, path, &body, || rec.count() == 1).await;
        assert_spent(&h, (size / 4) as f64, path);
        assert_nothing_held(&h, path);
    }
}

/// Every answer asked for is held, on a provider that is sent the count.
#[tokio::test]
async fn several_answers_sent_at_once_stay_within_the_key_cap() {
    let mut body = prompt(CHAT);
    body["n"] = json!(3);
    body["max_tokens"] = json!(1000);
    for (dialect, frames, answers) in [
        ("openai_chat", data(&[chat_half()]), 3),
        // Translated: `n` stays behind.
        ("anthropic_messages", anthropic_half(), 1),
        ("openai_responses", responses_half(), 1),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), frames, true).await;
        let h = paid(dialect, &base);
        // Room for three and a half requests with that many answers.
        let one = input_of(&body) + 2_000.0 * f64::from(answers);
        let served = served_at_once(&h, &rec, CHAT, &body, one).await;
        assert_eq!(served, 3, "{dialect}");
        let sent = rec.last_body();
        let count = sent.get("n").cloned();
        assert_eq!(count, (answers == 3).then(|| json!(3)), "{dialect}: {sent}");
    }
}

/// A small `max_tokens` beside the limit the provider is asked for.
#[tokio::test]
async fn a_second_output_limit_does_not_pass_the_key_cap() {
    for (path, field) in [
        (CHAT, "max_completion_tokens"),
        ("/v1/responses", "max_output_tokens"),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), anthropic_half(), true).await;
        let h = paid("anthropic_messages", &base);
        let mut body = prompt(path);
        body["max_tokens"] = json!(8);
        body[field] = json!(1000);
        let one = input_of(&body) + 2_000.0;
        let served = served_at_once(&h, &rec, path, &body, one).await;
        assert_eq!(served, 3, "{path}");
        assert_eq!(rec.last_body()["max_tokens"], 1000, "{path}");
    }
}

/// A small limit in a field the provider's API does not read is sent on, but
/// holds nothing down.
#[tokio::test]
async fn a_limit_the_provider_does_not_read_does_not_pass_the_key_cap() {
    for (dialect, path, frames, read, unread) in [
        (
            "openai_responses",
            "/v1/responses",
            responses_half(),
            "max_output_tokens",
            "max_tokens",
        ),
        (
            "openai_chat",
            CHAT,
            data(&[chat_half()]),
            "max_tokens",
            "max_output_tokens",
        ),
        (
            "anthropic_messages",
            "/v1/messages",
            anthropic_half(),
            "max_tokens",
            "max_completion_tokens",
        ),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), frames, true).await;
        let h = paid(dialect, &base);
        let mut body = prompt(path);
        body.as_object_mut().unwrap().remove(read);
        body[unread] = json!(1);
        let one = input_of(&body) + 2.0 * 4_096.0;
        let served = served_at_once(&h, &rec, path, &body, one).await;
        assert_eq!(served, 3, "{path}");
        let sent = rec.last_body();
        assert_eq!(sent[unread], 1, "{path}: {sent}");
        assert!(sent.get(read).is_none(), "{path}: {sent}");
    }
}

/// Sends `body` to `path` twice, on a provider with these `transforms` that
/// never answers, under a cap with room for one such request and not for two:
/// `output` tokens are held for the first, which goes as sent, and the second
/// is refused with `refusal`.
async fn assert_side_hold(path: &str, transforms: &str, body: &Value, output: f64, refusal: u16) {
    let at = format!("{path} {transforms} {body}");
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let h = priced_with("openai_responses", &base, [1e6, 2e6, 1.0], transforms);
    let one = input_of(body) + 2.0 * output;
    let app = as_key(&h, Some(one * 1.5));
    let first = tokio::spawn({
        let (app, path, body) = (app.clone(), path.to_string(), body.clone());
        async move { call(&app, &path, &body).await.status() }
    });
    let arrived = async {
        while rec.count() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SOON, arrived).await.expect("in time");
    // `one` counts the input in whole tokens, the hold does not.
    let over = h.state.pool.reserved_usd("paid") - one;
    assert!((-0.01..1.0).contains(&over), "{at}: {over}");
    let second = call(&app, path, body).await;
    assert_eq!(second.status(), refusal, "{at}");
    assert_eq!(rec.count(), 1, "{at}");
    assert_eq!(rec.last_body(), *body, "{at}");
    first.abort();
}

/// The API of a web search reads `max_output_tokens` and no other limit.
#[tokio::test]
async fn a_search_is_held_to_the_limit_its_api_reads() {
    for (field, output) in [("max_tokens", 4_096.0), ("max_output_tokens", 1.0)] {
        let mut body =
            json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]}});
        body[field] = json!(1);
        assert_side_hold("/v1/alpha/search", "{}", &body, output, 503).await;
    }
}

/// Compaction has no output limit in its API, so a small one in any field
/// holds nothing down; a larger one is still held.
#[tokio::test]
async fn a_compaction_is_held_to_the_default_output_or_a_larger_limit() {
    for transforms in ["{}", "{ inline_remote_images = true }"] {
        for (fields, output) in [
            (json!({}), 4_096.0),
            (json!({"max_tokens": 1}), 4_096.0),
            (json!({"max_output_tokens": 1}), 4_096.0),
            (json!({"max_completion_tokens": 1}), 4_096.0),
            (json!({"generationConfig": {"maxOutputTokens": 1}}), 4_096.0),
            (json!({"max_output_tokens": 10_000}), 10_000.0),
        ] {
            let mut body = json!({"model": MODEL, "input": [{"role": "user", "content": "x"}]});
            for (k, v) in fields.as_object().unwrap() {
                body[k] = v.clone();
            }
            assert_side_hold("/v1/responses/compact", transforms, &body, output, 429).await;
        }
    }
}

/// A Responses provider that inlines images is sent the client's own body, so
/// the output limit in it is the one held, in any number form its wire reads.
#[tokio::test]
async fn a_turn_on_a_provider_that_inlines_images_is_held_to_the_clients_limit() {
    for transforms in ["{}", "{ inline_remote_images = true }"] {
        for (fields, output) in [
            (json!({}), 4_096.0),
            (json!({"max_output_tokens": 1}), 1.0),
            (json!({"max_output_tokens": 10.0}), 10.0),
            (json!({"max_output_tokens": 10_000}), 10_000.0),
            (json!({"max_tokens": 1}), 4_096.0),
        ] {
            let mut body = json!({"model": MODEL, "input": [{"role": "user", "content": "x"}]});
            for (k, v) in fields.as_object().unwrap() {
                body[k] = v.clone();
            }
            assert_side_hold("/v1/responses", transforms, &body, output, 429).await;
        }
    }
}

/// With no limit of the client's, what is held is the one the router sends
/// an Anthropic provider, translated or rebuilt.
#[tokio::test]
async fn requests_with_no_output_limit_stay_within_the_key_cap() {
    for (path, transforms) in [
        (CHAT, "{}"),
        ("/v1/responses", "{}"),
        ("/v1/messages", "{ inline_remote_images = true }"),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), anthropic_half(), true).await;
        let h = priced_with("anthropic_messages", &base, [1e6, 2e6, 1.0], transforms);
        let mut body = prompt(path);
        let fields = body.as_object_mut().unwrap();
        fields.retain(|k, _| !["max_tokens", "max_output_tokens"].contains(&k.as_str()));
        let one = input_of(&body) + 2.0 * 8_192.0;
        let served = served_at_once(&h, &rec, path, &body, one).await;
        assert_eq!(served, 3, "{path}");
        assert_eq!(rec.last_body()["max_tokens"], 8_192, "{path}");
    }
}

/// A route that tries these providers in order, "p0" first: each a dialect,
/// a base URL, USD per million output tokens (all else is free) and more
/// lines of its table.
fn in_order(providers: &[(&str, &str, f64, &str)]) -> Harness {
    let (mut tables, mut tiers) = (String::new(), String::new());
    for (i, (dialect, base, output, more)) in providers.iter().enumerate() {
        tables += &format!(
            r#"
            [[api_providers]]
            id = "p{i}"
            dialect = "{dialect}"
            base_url = "{base}"
            pricing = {{ output_per_mtok = {output:?} }}
            {more}
            "#
        );
        tiers += &format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"p{i}\"] }}\n"
        );
    }
    Harness::new(&format!(
        "{tables}\n[[models]]\nmodel = \"{MODEL}\"\n{tiers}"
    ))
}

/// A provider whose transforms remove the thinking is sent the model's
/// default limit, so no more than that is held: under a cap with room for two
/// such requests, not for one with its thinking beside another.
#[tokio::test]
async fn thinking_the_provider_is_not_sent_is_not_held() {
    for (transforms, limit) in [
        ("{ strip_thinking_fields = true }", 32_000),
        ("{ drop_fields = [\"thinking\"] }", 32_000),
        ("{}", 128_000),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), anthropic_half(), true).await;
        let more = format!(
            "transforms = {transforms}\nmodel_aliases = {{ \"{MODEL}\" = \"claude-opus-5-5\" }}"
        );
        let h = in_order(&[("anthropic_messages", &base, 1e6, &more)]);
        let app = as_key(&h, Some(80_000.0));
        let mut body = prompt(CHAT);
        body.as_object_mut().unwrap().remove("max_tokens");
        body["reasoning_effort"] = json!("max");

        let first = call(&app, CHAT, &body).await;
        assert_eq!(first.status(), 200, "{transforms}");
        assert_eq!(rec.last_body()["max_tokens"], limit, "{transforms}");
        assert_eq!(h.state.pool.reserved_usd("p0"), f64::from(limit));

        let second = call(&app, CHAT, &body).await;
        let want = if limit == 32_000 { 200 } else { 429 };
        assert_eq!(second.status(), want, "{transforms}");
        // The default is still held for each.
        let third = call(&app, CHAT, &body).await;
        assert_eq!(third.status(), 429, "{transforms}");
        assert_eq!(rec.count(), if want == 200 { 2 } else { 1 });
    }
}

/// A compaction and a web search, neither of which an Anthropic provider can
/// take.
fn side_requests() -> [(&'static str, Value); 2] {
    [
        (
            "/v1/responses/compact",
            json!({"model": MODEL, "input": [{"role": "user", "content": "x"}]}),
        ),
        (
            "/v1/alpha/search",
            json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]}}),
        ),
    ]
}

/// Asserts that a provider that cannot take the request at `path` holds
/// nothing: a dear one never keeps it from a later one the cap has room for.
async fn assert_a_dear_provider_only_declines(path: &'static str, body: Value) {
    let (dear_rec, rec) = (Recorder::default(), Recorder::default());
    let dear = waiting(dear_rec.clone(), None).await;
    // The first request waits; any other is answered.
    let cheap = spawn(Router::new().fallback({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                if rec.count() == 1 {
                    futures::future::pending::<()>().await;
                }
                json_resp(200, json!({"id": "r", "output": []}))
            }
        }
    }))
    .await;
    // At 4,096 output tokens each: $409,600 and $4,096.
    let h = in_order(&[
        ("anthropic_messages", &dear, 100e6, ""),
        ("openai_responses", &cheap, 1e6, ""),
    ]);
    let app = as_key(&h, Some(10_000.0));
    let first = tokio::spawn({
        let (app, body) = (app.clone(), body.clone());
        async move { call(&app, path, &body).await.status() }
    });
    let arrived = async {
        while rec.count() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SOON, arrived).await.expect("in time");
    assert_eq!(h.state.pool.reserved_usd("p0"), 0.0, "{path}");
    assert_eq!(h.state.pool.reserved_usd("p1"), 4_096.0, "{path}");

    let second = call(&app, path, &body).await;
    assert_eq!(second.status(), 200, "{path}");
    assert_eq!((dear_rec.count(), rec.count()), (0, 2), "{path}");
    first.abort();
}

#[tokio::test]
async fn a_compaction_is_not_held_to_a_provider_that_cannot_take_it() {
    let [(path, body), _] = side_requests();
    assert_a_dear_provider_only_declines(path, body).await;
}

#[tokio::test]
async fn a_search_is_not_held_to_a_provider_that_cannot_take_it() {
    let [_, (path, body)] = side_requests();
    assert_a_dear_provider_only_declines(path, body).await;
}

/// What a client and the error log read of an answer: status, error type,
/// router error header, retry hint and the last row's kind, if any row.
async fn answer(
    h: &Harness,
    resp: Response,
) -> (u16, String, Option<String>, bool, Option<String>) {
    let status = resp.status().as_u16();
    let why = resp.headers().get("x-pill-router-error");
    let why = why.map(|v| v.to_str().unwrap().to_string());
    let hinted = retry_after(&resp).is_some();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let kind = body["error"]["type"].as_str().unwrap().to_string();
    let rows = h.db.recent_errors(1).unwrap();
    let row = rows.first().map(|r| r.kind.clone());
    (status, kind, why, hinted, row)
}

/// What a route answers with no provider that can take the endpoint: whether
/// the pool would refuse the provider still decides it.
#[tokio::test]
async fn a_route_that_cannot_take_the_endpoint_answers_by_its_provider_state() {
    let [(compact, compaction), (search, query)] = side_requests();
    let declined = (
        503,
        "overloaded_error",
        Some("compaction_unsupported"),
        "compaction_unsupported",
    );
    let failed = (
        503,
        "overloaded_error",
        Some("all_targets_failed"),
        "all_targets_failed",
    );
    for (state, more, want) in [
        ("up", "", declined),
        ("cap reached", "daily_cap_usd = 1.0", failed),
        ("paused", "daily_cap_usd = 0.0", failed),
        (
            "breaker open",
            "breaker = { failure_threshold = 1 }",
            failed,
        ),
        // Under its own cap, with no room for the compaction's $4,096.
        ("held in flight", "daily_cap_usd = 100.0", declined),
    ] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = in_order(&[("anthropic_messages", &base, 1e6, more)]);
        let cfg = h.state.config.current();
        let p = cfg.api_provider("p0").unwrap();
        let spent = UsageRecord {
            ts: chrono::Utc::now(),
            model: MODEL.into(),
            target: "api:p0".into(),
            requests: 1,
            actual_api_usd: 1.0,
            ..Default::default()
        };
        match state {
            "cap reached" => h.db.record_usage(&spent).unwrap(),
            "breaker open" => h.state.pool.record_failure(p, MODEL),
            _ => {}
        }
        // The hold of another request, until the end of this case.
        let held = (state == "held in flight").then(|| h.state.pool.admit(p, MODEL, 8.0).unwrap());
        let app = as_key(&h, Some(10_000.0));
        let got = answer(&h, call(&app, compact, &compaction).await).await;
        let (status, kind, why, row) = want;
        let why = why.map(str::to_string);
        let want = (status, kind.to_string(), why, false, Some(row.to_string()));
        assert_eq!(got, want, "{state}");
        let got = answer(&h, call(&app, search, &query).await).await;
        let want = (400, "invalid_request_error".to_string(), None, false);
        assert_eq!((got.0, got.1, got.2, got.3), want, "{state}");
        assert_eq!(got.4.as_deref(), Some("search_unsupported"), "{state}");
        assert_eq!(rec.count(), 0, "{state}");
        drop(held);
    }
}

/// Once its cooldown has run out, an open breaker lets one request through as
/// a probe. A compaction the provider declines is never sent, so it is none.
#[tokio::test]
async fn a_declined_compaction_does_not_probe_an_open_breaker_that_has_run_out() {
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let breaker = "breaker = { failure_threshold = 1, cooldown_secs = 0 }";
    let h = in_order(&[("anthropic_messages", &base, 1e6, breaker)]);
    let cfg = h.state.config.current();
    let pool = &h.state.pool;
    pool.record_failure(cfg.api_provider("p0").unwrap(), MODEL);
    assert_eq!(pool.breaker_state("p0", MODEL), BreakerState::Open);
    assert_eq!(pool.breaker_open_until("p0", MODEL), None, "run out");

    let [(path, body), _] = side_requests();
    let got = answer(&h, call(&as_key(&h, None), path, &body).await).await;
    let declined = Some("compaction_unsupported");
    assert_eq!((got.0, got.2.as_deref()), (503, declined));
    assert_eq!(pool.breaker_state("p0", MODEL), BreakerState::Open);
    assert_eq!(rec.count(), 0);
}

/// With another request of the key in flight, a compaction no provider can
/// take is declined as it is without one, never refused for the key's cap.
#[tokio::test]
async fn a_compaction_no_provider_can_take_is_declined_whatever_is_in_flight() {
    let base = upstream(Recorder::default(), anthropic_half(), true).await;
    let h = in_order(&[("anthropic_messages", &base, 1e6, "")]);
    let app = as_key(&h, Some(1_000.0));
    let held = call(&app, "/v1/messages", &prompt("/v1/messages")).await;
    assert_eq!(held.status(), 200);
    let [(path, body), _] = side_requests();
    let got = answer(&h, call(&app, path, &body).await).await;
    assert_eq!(got.0, 503, "{got:?}");
    let declined = Some("compaction_unsupported".to_string());
    let want = (
        503,
        "overloaded_error".to_string(),
        declined.clone(),
        false,
        declined,
    );
    assert_eq!(got, want);
}

/// A client's limit or count that the provider is not sent is not what is
/// held.
#[tokio::test]
async fn fields_the_provider_is_not_sent_do_not_change_the_hold() {
    let gemini =
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "half"}]}}]});
    for (dialect, transforms, frames, output) in [
        ("openai_chat", "{ drop_fields = [\"n\"] }", chat_half(), 8.0),
        (
            "openai_chat",
            "{ drop_fields = [\"n\", \"max_tokens\"] }",
            chat_half(),
            4_096.0,
        ),
        // The test route makes images: no limit is sent to Gemini.
        ("gemini_native", "{}", gemini, 4_096.0),
    ] {
        let rec = Recorder::default();
        let base = upstream(rec.clone(), data(&[frames]), true).await;
        let h = priced_with(dialect, &base, [1e6, 2e6, 1.0], transforms);
        let mut body = prompt(CHAT);
        body["n"] = json!(3);
        let one = input_of(&body) + 2.0 * output;
        let served = served_at_once(&h, &rec, CHAT, &body, one).await;
        assert_eq!(served, 3, "{dialect} {transforms}");
        let sent = rec.last_body();
        assert!(sent.get("n").is_none(), "{sent}");
        let limit = sent
            .get("max_tokens")
            .or(sent.pointer("/generationConfig/maxOutputTokens"));
        assert_eq!(limit.is_some(), output == 8.0, "{sent}");
    }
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

/// An upstream that records each request, then answers it with `answer` or,
/// without one, never.
async fn waiting(rec: Recorder, answer: Option<(u16, Value)>) -> String {
    spawn(Router::new().fallback(move |h: HeaderMap, b: Bytes| {
        let (rec, answer) = (rec.clone(), answer.clone());
        async move {
            rec.record(&h, &b);
            match answer {
                Some((status, v)) => json_resp(status, v),
                None => futures::future::pending().await,
            }
        }
    }))
    .await
}

/// Like [`paid`], with a provider for each of `bases` ("paid", "paid1", ...)
/// tried in order.
fn paid_in_order(dialect: &str, bases: &[&str]) -> Harness {
    let id = |i: usize| match i {
        0 => "paid".to_string(),
        i => format!("paid{i}"),
    };
    let mut toml = String::new();
    for (i, base) in bases.iter().enumerate() {
        toml += &format!(
            r#"
            [[api_providers]]
            id = "{}"
            dialect = "{dialect}"
            base_url = "{base}"
            [api_providers.pricing]
            input_per_mtok = 1000000.0
            output_per_mtok = 2000000.0
            per_image = 1.0
            "#,
            id(i)
        );
    }
    toml += &format!("[[models]]\nmodel = \"{MODEL}\"\nimage_generation = true\n");
    for i in 0..bases.len() {
        toml += &format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"{}\"] }}\n",
            id(i)
        );
    }
    Harness::new(&toml)
}

const SOON: std::time::Duration = std::time::Duration::from_secs(10);

/// Sends the request and leaves once `ready`, with no answer yet.
async fn leave_when(app: &Router, path: &str, body: &Value, ready: impl Fn() -> bool) {
    let request = async {
        let resp = call(app, path, body).await;
        panic!("answered {} before the client left", resp.status());
    };
    let ready = async {
        while !ready() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = request => {}
        r = tokio::time::timeout(SOON, ready) => r.expect("ready in time"),
    }
}

/// Reads `resp` until `want` has come, then hangs up.
async fn read_until(resp: Response, want: &str) {
    let mut body = resp.into_body();
    let mut seen = String::new();
    while !seen.contains(want) {
        let frame = tokio::time::timeout(SOON, body.frame()).await;
        let frame = frame.expect("frame").unwrap().unwrap();
        seen.push_str(&String::from_utf8_lossy(frame.data_ref().unwrap()));
    }
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {"id": "m", "model": MODEL,
        "usage": {"input_tokens": 3}}})
}

fn image_request(n: u64) -> Value {
    json!({"model": MODEL, "prompt": "x", "n": n})
}

const CHAT: &str = "/v1/chat/completions";
const IMAGES: &str = "/v1/images/generations";

/// The request's own size in tokens: its input when none is reported.
fn input_of(body: &Value) -> f64 {
    (body.to_string().len() / 4) as f64
}

fn assert_nothing_held(h: &Harness, what: &str) {
    assert_eq!(h.state.pool.reserved_usd("paid"), 0.0, "{what}");
}

#[tokio::test]
async fn a_stream_left_before_its_first_output_is_charged_its_input() {
    // Nothing came at all: the request's own size.
    for (dialect, path) in [
        ("openai_chat", CHAT),
        ("openai_responses", "/v1/responses"),
        ("anthropic_messages", "/v1/messages"),
        ("openai_chat", "/v1/messages"),
    ] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = paid(dialect, &base);
        let body = prompt(path);
        let app = as_key(&h, Some(1000.0));
        leave_when(&app, path, &body, || rec.count() == 1).await;
        let what = format!("{dialect} {path}");
        assert_spent(&h, input_of(&body), &what);
        assert_nothing_held(&h, &what);
    }
}

/// The input a provider reported wins over the estimate, whether the client
/// leaves before the reply commits, before it reads any of it, or after.
#[tokio::test]
async fn a_stream_left_before_its_first_output_is_charged_the_input_reported() {
    let path = "/v1/messages";
    let rec = Recorder::default();
    let base = upstream(rec.clone(), data(&[message_start()]), true).await;
    let h = paid("anthropic_messages", &base);
    let app = as_key(&h, Some(1000.0));
    let body = prompt(path);
    let wait = std::time::Duration::from_secs(1);
    let left = tokio::time::timeout(wait, call(&app, path, &body)).await;
    assert!(left.is_err(), "no output, so no reply");
    assert_eq!(rec.count(), 1);
    assert_spent(&h, 3.0, "before the reply commits");
    assert_nothing_held(&h, "before the reply commits");

    // A keepalive commits the reply without any output.
    let keepalive = data(&[
        message_start(),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": ""}}),
    ]);
    for read in [false, true] {
        let base = upstream(Recorder::default(), keepalive.clone(), true).await;
        let h = paid("anthropic_messages", &base);
        let app = as_key(&h, Some(1000.0));
        let resp = call(&app, path, &prompt(path)).await;
        assert_eq!(resp.status(), 200);
        if read {
            read_until(resp, "thinking_delta").await;
        } else {
            drop(resp);
        }
        assert_spent(&h, 3.0, &format!("after a keepalive, read: {read}"));
        assert_nothing_held(&h, "after a keepalive");
    }
}

/// Zeros at a stream's start are a placeholder, not a report: the input is
/// charged by the request's size.
#[tokio::test]
async fn a_stream_that_starts_with_zero_usage_is_charged_its_input() {
    let path = "/v1/messages";
    let start = json!({"type": "message_start", "message": {"id": "m", "model": MODEL,
        "usage": {"input_tokens": 0, "output_tokens": 0}}});
    let body = prompt(path);
    let input = input_of(&body);

    let base = upstream(Recorder::default(), data(&[start]), true).await;
    let h = paid("anthropic_messages", &base);
    let app = as_key(&h, Some(1000.0));
    let wait = std::time::Duration::from_secs(1);
    let left = tokio::time::timeout(wait, call(&app, path, &body)).await;
    assert!(left.is_err(), "no output, so no reply");
    assert_spent(&h, input, "before the reply commits");

    let half = anthropic_half().replace("\"input_tokens\":3", "\"input_tokens\":0");
    assert!(half.contains("\"input_tokens\":0"), "{half}");
    let base = upstream(Recorder::default(), half, true).await;
    let h = paid("anthropic_messages", &base);
    let app = as_key(&h, Some(1000.0));
    read_half(call(&app, path, &body).await).await;
    assert_spent(&h, input + 2.0, "after some output");
}

/// What a client leaves waiting is priced by the length of its text, even
/// text that looks like a file, and by a flat 1,500 tokens for a real one.
#[tokio::test]
async fn text_that_looks_like_a_file_is_charged_in_full() {
    let filler = "0123456789abcdef".repeat(2_000);
    let url = format!("data:image/png;base64,{filler}");
    let anthropic = json!({"type": "image",
        "source": {"type": "base64", "media_type": "image/png", "data": filler}});
    for (dialect, path, image) in [
        (
            "openai_chat",
            CHAT,
            json!({"type": "image_url", "image_url": {"url": url}}),
        ),
        (
            "openai_responses",
            "/v1/responses",
            json!({"type": "input_image", "image_url": url}),
        ),
        ("anthropic_messages", "/v1/messages", anthropic),
    ] {
        let key = if path == "/v1/responses" {
            "input"
        } else {
            "messages"
        };
        for (content, file) in [
            (json!(format!("{filler} {filler};base64,")), false),
            (json!(filler), false),
            (json!([image]), true),
        ] {
            let rec = Recorder::default();
            let base = waiting(rec.clone(), None).await;
            let h = paid(dialect, &base);
            let app = as_key(&h, Some(1e9));
            let mut body = prompt(path);
            body[key][0]["content"] = content;
            leave_when(&app, path, &body, || rec.count() == 1).await;
            let raw = body.to_string().len();
            let counted = if file {
                raw - (filler.len() - 6_000)
            } else {
                raw
            };
            let what = format!("{path}, a file: {file}");
            assert_spent(&h, (counted / 4) as f64, &what);
        }
    }
}

/// A provider without prices bills nothing: no estimate, and no row at all
/// for a client that left while waiting.
#[tokio::test]
async fn nothing_is_estimated_without_prices() {
    let rows = |h: &Harness| {
        let hour = chrono::Utc::now() - chrono::Duration::hours(2);
        h.db.usage_since(hour).unwrap()
    };
    for (path, body) in [(CHAT, prompt(CHAT)), (IMAGES, image_request(3))] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = priced("openai_chat", &base, [0.0; 3]);
        let app = as_key(&h, Some(1000.0));
        leave_when(&app, path, &body, || rec.count() == 1).await;
        assert!(rows(&h).is_empty(), "{path}: {:?}", rows(&h));
    }
    // After some output the request counts, without tokens nobody reported.
    let base = upstream(Recorder::default(), data(&[chat_half()]), true).await;
    let h = priced("openai_chat", &base, [0.0; 3]);
    let app = as_key(&h, Some(1000.0));
    read_half(call(&app, CHAT, &prompt(CHAT)).await).await;
    let rows = rows(&h);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let r = &rows[0];
    assert_eq!((r.requests, r.input_tokens, r.output_tokens), (1, 0, 0));
}

#[tokio::test]
async fn an_image_count_out_of_range_is_refused_before_any_provider() {
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1e9));
    for n in [
        json!(101),
        json!(1_000_000_000),
        json!(u64::MAX),
        json!(1e300),
        json!(1.5),
        json!(-1),
        json!("2"),
        json!(true),
        json!([2]),
    ] {
        let body = json!({"model": MODEL, "prompt": "x", "n": n});
        let resp = tokio::time::timeout(SOON, call(&app, IMAGES, &body)).await;
        let resp = resp.unwrap_or_else(|_| panic!("n = {n} was sent on"));
        assert_eq!(resp.status(), 400, "n = {n}");
        let answer = resp.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["error"]["type"], "invalid_request_error", "{answer}");
    }
    assert_eq!(rec.count(), 0);
    assert_spent(&h, 0.0, "refused");
    assert_nothing_held(&h, "refused");

    // Up to the limit, and what never named a count.
    for (n, want) in [
        (json!(100), 100.0),
        (json!(2.0), 2.0),
        (json!(0), 1.0),
        (Value::Null, 1.0),
    ] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1e9));
        let body = json!({"model": MODEL, "prompt": "x", "n": n});
        leave_when(&app, IMAGES, &body, || rec.count() == 1).await;
        assert_spent(&h, want, &format!("n = {n}"));
    }
}

/// A price so high that a request's cost is infinite: never stored, for it
/// would stay in every total.
#[tokio::test]
async fn an_amount_that_is_not_finite_is_not_stored() {
    let prices = [0.0, 0.0, 1e308];
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let h = priced("openai_chat", &base, prices);
    let app = as_key(&h, None);
    leave_when(&app, IMAGES, &image_request(100), || rec.count() == 1).await;
    assert_spent(&h, 0.0, "left");

    let image = json!({"b64_json": "aW1n"});
    let answer = json!({"created": 1, "data": [image, image]});
    let base = waiting(Recorder::default(), Some((200, answer))).await;
    let h = priced("openai_chat", &base, prices);
    let app = as_key(&h, None);
    assert_eq!(call(&app, IMAGES, &image_request(2)).await.status(), 200);
    assert_spent(&h, 0.0, "answered");
}

/// What came with the commit counts even if the client reads none of it.
#[tokio::test]
async fn a_reply_left_unread_is_charged_what_had_come() {
    let path = "/v1/messages";
    let base = upstream(Recorder::default(), anthropic_half(), true).await;
    let h = paid("anthropic_messages", &base);
    let app = as_key(&h, Some(1000.0));
    drop(call(&app, path, &prompt(path)).await);
    assert_spent(&h, 3.0 + 2.0, "unread");
}

#[tokio::test]
async fn a_non_streaming_request_left_while_waiting_is_charged_its_input() {
    for (dialect, path) in [
        ("openai_chat", CHAT),
        // Translated.
        ("openai_chat", "/v1/messages"),
        ("anthropic_messages", "/v1/messages"),
    ] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = paid(dialect, &base);
        let app = as_key(&h, Some(1000.0));
        let mut body = prompt(path);
        body["stream"] = json!(false);
        leave_when(&app, path, &body, || rec.count() == 1).await;
        let what = format!("{dialect} {path}");
        assert_spent(&h, input_of(&body), &what);
        assert_nothing_held(&h, &what);
    }
}

#[tokio::test]
async fn an_image_request_left_while_waiting_is_charged_per_image_asked_for() {
    for n in [1, 3] {
        let rec = Recorder::default();
        let base = waiting(rec.clone(), None).await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        leave_when(&app, IMAGES, &image_request(n), || rec.count() == 1).await;
        assert_spent(&h, n as f64, &format!("{n} images"));
        assert_nothing_held(&h, &format!("{n} images"));
    }
}

/// A provider that takes the connection and never speaks TLS never gets the
/// request itself.
#[tokio::test]
async fn a_request_that_never_reached_the_provider_is_not_charged() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    tokio::spawn({
        let connected = connected.clone();
        async move {
            let _conn = listener.accept().await.unwrap();
            connected.store(true, std::sync::atomic::Ordering::SeqCst);
            futures::future::pending::<()>().await;
        }
    });
    for (path, body) in [(CHAT, prompt(CHAT)), (IMAGES, image_request(1))] {
        connected.store(false, std::sync::atomic::Ordering::SeqCst);
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        if path == CHAT {
            let ready = || connected.load(std::sync::atomic::Ordering::SeqCst);
            leave_when(&app, path, &body, ready).await;
        } else {
            let wait = std::time::Duration::from_millis(300);
            let left = tokio::time::timeout(wait, call(&app, path, &body)).await;
            assert!(left.is_err());
        }
        assert_spent(&h, 0.0, path);
        assert_nothing_held(&h, path);
    }
}

#[tokio::test]
async fn a_rejected_attempt_is_not_charged() {
    let error = json!({"error": {"message": "no", "type": "invalid_request_error"}});
    for status in [400, 401, 429, 500] {
        for (path, body) in [(CHAT, prompt(CHAT)), (IMAGES, image_request(1))] {
            let rec = Recorder::default();
            let base = waiting(rec.clone(), Some((status, error.clone()))).await;
            let h = paid("openai_chat", &base);
            let app = as_key(&h, Some(1000.0));
            let resp = call(&app, path, &body).await;
            assert_ne!(resp.status(), 200);
            assert!(rec.count() >= 1);
            let what = format!("{status} {path}");
            assert_spent(&h, 0.0, &what);
            assert_nothing_held(&h, &what);
        }
    }
}

/// Rejected by its status, though the client leaves before the error's text
/// has all come.
#[tokio::test]
async fn a_rejection_left_half_read_is_not_charged() {
    for (path, body) in [(CHAT, prompt(CHAT)), (IMAGES, image_request(1))] {
        let rec = Recorder::default();
        let base = spawn(Router::new().fallback({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    let head = futures::stream::once(async { Ok::<_, std::io::Error>("{") });
                    Response::builder()
                        .status(400)
                        .body(Body::from_stream(head.chain(futures::stream::pending())))
                        .unwrap()
                }
            }
        }))
        .await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        let wait = std::time::Duration::from_secs(1);
        let left = tokio::time::timeout(wait, call(&app, path, &body)).await;
        assert!(left.is_err(), "{path}: the error text never ends");
        assert_eq!(rec.count(), 1);
        assert_spent(&h, 0.0, path);
        assert_nothing_held(&h, path);
    }
}

/// Only the attempt the client left is charged, never the one before it.
#[tokio::test]
async fn an_attempt_that_failed_over_is_not_charged() {
    for (path, body, want) in [
        (CHAT, prompt(CHAT), input_of(&prompt(CHAT))),
        (IMAGES, image_request(2), 2.0),
    ] {
        let error = json!({"error": {"message": "down"}});
        let first = waiting(Recorder::default(), Some((500, error))).await;
        let rec = Recorder::default();
        let second = waiting(rec.clone(), None).await;
        let h = paid_in_order("openai_chat", &[&first, &second]);
        let app = as_key(&h, Some(1000.0));
        leave_when(&app, path, &body, || rec.count() == 1).await;
        assert_eq!(h.state.pool.spend_today("paid"), 0.0, "{path}");
        assert_eq!(h.state.pool.spend_today("paid1"), want, "{path}");
        let key = &h.db.list_api_keys().unwrap()[0];
        assert_eq!(key.spent_usd, want, "{path}: once");
        assert_eq!(h.state.pool.reserved_usd("paid1"), 0.0, "{path}");
    }
}

/// A stream that breaks off before any output failed over: no estimate.
#[tokio::test]
async fn a_stream_that_fails_before_its_first_output_is_not_charged() {
    let failed = data(&[
        message_start(),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
    ]);
    let base = upstream(Recorder::default(), failed, false).await;
    let h = paid("anthropic_messages", &base);
    let app = as_key(&h, Some(1000.0));
    let resp = call(&app, "/v1/messages", &prompt("/v1/messages")).await;
    assert_ne!(resp.status(), 200);
    assert_spent(&h, 0.0, "failed");
    assert_nothing_held(&h, "failed");
}

/// The hold goes with the client, and what it leaves behind is the charge.
#[tokio::test]
async fn an_early_exit_frees_the_hold_of_its_key() {
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let h = paid("openai_chat", &base);
    let body = prompt(CHAT);
    // Room for one request (its input and 8 output tokens) after the input
    // of an earlier one, but never for two at once.
    let input = input_of(&body);
    let app = as_key(&h, Some(2.0 * input + 17.0));
    for sent in 1..=2 {
        leave_when(&app, CHAT, &body, || rec.count() == sent).await;
        assert_spent(&h, input * sent as f64, "after an early exit");
        assert_nothing_held(&h, "after an early exit");
    }
    leave_when(&app, IMAGES, &image_request(1), || rec.count() == 3).await;
    assert_spent(&h, 2.0 * input + 1.0, "after an image");
    assert_nothing_held(&h, "after an image");
}

/// What the first key was charged by the moment the request now in flight no
/// longer holds anything, as seen by another thread.
fn spent_as_the_hold_ends(h: &Harness) -> std::thread::JoinHandle<f64> {
    let (state, db) = (h.state.clone(), h.db.clone());
    assert!(state.pool.reserved_usd("paid") > 0.0, "nothing in flight");
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while state.pool.reserved_usd("paid") > 0.0 {
            assert!(start.elapsed() < SOON, "the hold never ended");
            std::hint::spin_loop();
        }
        db.list_api_keys().unwrap()[0].spent_usd
    })
}

/// A parallel request never sees a moment with neither the hold nor the
/// spend, however the request ends.
#[tokio::test]
async fn spend_is_recorded_before_the_hold_ends() {
    let path = "/v1/messages";
    for _ in 0..20 {
        // Left after some output.
        let base = upstream(Recorder::default(), anthropic_half(), true).await;
        let h = paid("anthropic_messages", &base);
        let resp = call(&as_key(&h, Some(1000.0)), path, &prompt(path)).await;
        let seen = spent_as_the_hold_ends(&h);
        read_half(resp).await;
        assert_eq!(seen.join().unwrap(), 5.0, "left after output");

        // Left while waiting.
        for (path, body, want) in [
            (CHAT, prompt(CHAT), input_of(&prompt(CHAT))),
            (IMAGES, image_request(1), 1.0),
        ] {
            let rec = Recorder::default();
            let base = waiting(rec.clone(), None).await;
            let h = paid("openai_chat", &base);
            let app = as_key(&h, Some(1000.0));
            let seen = std::cell::OnceCell::new();
            leave_when(&app, path, &body, || {
                let sent = rec.count() == 1;
                if sent {
                    seen.get_or_init(|| spent_as_the_hold_ends(&h));
                }
                sent
            })
            .await;
            let seen = seen.into_inner().unwrap().join().unwrap();
            assert_eq!(seen, want, "left waiting on {path}");
        }
    }
}

fn retry_after(resp: &Response) -> Option<(&str, &str)> {
    let get = |name| resp.headers().get(name).map(|v| v.to_str().unwrap());
    match (get("retry-after"), get("retry-after-ms")) {
        (Some(s), Some(ms)) => Some((s, ms)),
        (None, None) => None,
        odd => panic!("only one retry hint: {odd:?}"),
    }
}

/// Requests in flight end soon, so their refusal names a retry time; a cap
/// that recorded spend has reached holds for the month and names none.
#[tokio::test]
async fn only_requests_in_flight_give_the_refusal_a_retry_time() {
    let search = json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]}});
    let path = "/v1/responses";
    for (path, body, status) in [
        (path, prompt(path), 429),
        (IMAGES, image_request(1), 429),
        ("/v1/alpha/search", search, 503),
    ] {
        let base = upstream(Recorder::default(), responses_half(), true).await;
        let h = paid("openai_responses", &base);
        let first = prompt("/v1/responses");
        let cap = input_of(&first) + 16.0;
        let app = as_key(&h, Some(cap));
        let held = call(&app, "/v1/responses", &first).await;
        assert_eq!(held.status(), 200);
        let refused = call(&app, path, &body).await;
        assert_eq!(refused.status(), status, "{path}");
        assert_eq!(retry_after(&refused), Some(("2", "2000")), "{path}");

        // Reached by recorded spend, with that request still in flight and
        // without it.
        let key = h.db.list_api_keys().unwrap()[0].id.clone();
        h.db.add_api_key_spend(&key, cap, chrono::Utc::now())
            .unwrap();
        let refused = call(&app, path, &body).await;
        assert_eq!(refused.status(), status, "{path}");
        assert_eq!(retry_after(&refused), None, "{path}");
        drop(held);
        let refused = call(&app, path, &body).await;
        assert_eq!(refused.status(), status, "{path}");
        assert_eq!(retry_after(&refused), None, "{path}");
    }
}

#[tokio::test]
async fn a_failed_key_lookup_is_a_server_error_not_a_reached_cap() {
    let rec = Recorder::default();
    let base = waiting(rec.clone(), None).await;
    let h = paid("openai_responses", &base);
    let app = as_key(&h, Some(1000.0));
    h.db.with(|c| c.execute_batch("ALTER TABLE api_keys RENAME TO gone"))
        .unwrap();
    let search = json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]}});
    for (path, body) in [
        ("/v1/responses", prompt("/v1/responses")),
        (IMAGES, image_request(1)),
        ("/v1/alpha/search", search),
    ] {
        let resp = call(&app, path, &body).await;
        assert_eq!(resp.status(), 500, "{path}");
        assert_eq!(retry_after(&resp), None, "{path}");
        let answer = resp.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["error"]["type"], "api_error", "{path}: {answer}");
        assert_nothing_held(&h, path);
    }
    assert_eq!(rec.count(), 0);
}

/// Watching the request go out leaves it as it was: sized, not chunked.
#[tokio::test]
async fn a_request_goes_upstream_with_its_length() {
    let rec = Recorder::default();
    let answer = json!({"created": 1, "data": [{"b64_json": "aW1n"}]});
    let base = waiting(rec.clone(), Some((200, answer))).await;
    let h = paid("openai_chat", &base);
    for (path, body) in [(CHAT, prompt(CHAT)), (IMAGES, image_request(1))] {
        call(&h.app, path, &body).await;
        let headers = rec.last_headers();
        let len = rec.last_body().to_string().len().to_string();
        assert_eq!(headers["content-length"], len.as_str(), "{path}");
        assert!(!headers.contains_key("transfer-encoding"), "{path}");
        assert_eq!(headers["content-type"], "application/json", "{path}");
    }
}

/// A stream chunk for the tool call at `index`; `id` starts it.
fn call_chunk(index: u64, id: Option<&str>, args: &str) -> Value {
    let mut tc = json!({"index": index, "function": {"arguments": args}});
    if let Some(id) = id {
        tc["id"] = json!(id);
        tc["function"]["name"] = json!(format!("fn_{id}"));
    }
    chat_chunk(json!({"tool_calls": [tc]}), Value::Null)
}

/// Two calls of one turn, the second one's arguments in small pieces, sent
/// one after the other or interleaved.
fn two_calls(interleaved: bool) -> Vec<Value> {
    let first = [
        call_chunk(0, Some("a"), "{\"x\":"),
        call_chunk(0, None, "1}"),
    ];
    let mut second = vec![call_chunk(1, Some("b"), "{\"y\":\"")];
    second.extend(
        "0123456789"
            .chars()
            .map(|c| call_chunk(1, None, &c.to_string())),
    );
    second.push(call_chunk(1, None, "\"}"));
    let [open, close] = first;
    if interleaved {
        [vec![open], second, vec![close]].concat()
    } else {
        [vec![open, close], second].concat()
    }
}

/// A call held back until the one before it is whole is charged once: the
/// order the upstream sent the calls in changes nothing.
#[tokio::test]
async fn interleaved_calls_are_estimated_like_calls_in_sequence() {
    // `{"x":1}` and `{"y":"0123456789"}`: 25 bytes.
    let output = 25_f64 / 4.0;
    for path in ["/v1/messages", "/v1/responses", CHAT] {
        for stream in [true, false] {
            for interleaved in [false, true] {
                let mut frames = two_calls(interleaved);
                frames.push(chat_chunk(json!({}), json!("tool_calls")));
                let frames = data(&frames) + "data: [DONE]\n\n";
                let base = upstream(Recorder::default(), frames, false).await;
                let h = paid("openai_chat", &base);
                let app = as_key(&h, Some(1000.0));
                let mut body = prompt(path);
                body["stream"] = json!(stream);
                let resp = call(&app, path, &body).await;
                assert_eq!(resp.status(), 200);
                resp.into_body().collect().await.unwrap();
                assert_spent(
                    &h,
                    input_of(&body) + 2.0 * output.ceil(),
                    &format!("{path}, stream: {stream}, interleaved: {interleaved}"),
                );
            }
        }
    }
}

/// A reply that ends while a call is held is charged for what was read of
/// it, once. The held call is never sent: the one before it is unfinished,
/// and finishing that one would hand the client cut arguments to run.
#[tokio::test]
async fn a_reply_that_ends_while_a_call_is_held_is_charged_for_it() {
    // `{"x":` and `{"y":"0123456789"}`, as when it had been handed out.
    ends_while_held(&["/v1/messages", "/v1/responses"], 5 + 18).await;
}

/// Passed through as it came, nothing is held: only the arguments count.
#[tokio::test]
async fn a_passed_through_reply_that_ends_early_is_charged_what_came() {
    ends_while_held(&[CHAT], 5 + 18).await;
}

/// An upstream whose connection breaks after `frames`.
async fn cut_off(frames: String) -> String {
    spawn(Router::new().fallback(move || {
        let frames = frames.clone();
        async move {
            let head = futures::stream::once(async move { Ok(frames) });
            let cut = futures::stream::once(async {
                // Once the frames are out.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Err(std::io::Error::other("cut"))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(head.chain(cut)))
                .unwrap()
        }
    }))
    .await
}

/// Two interleaved calls, the first never finished: first the connection
/// breaks, then the client leaves. Each is charged for `bytes` of output.
async fn ends_while_held(paths: &[&str], bytes: u32) {
    let mut sent = two_calls(true);
    sent.pop();
    for &path in paths {
        let body = prompt(path);
        let want = input_of(&body) + 2.0 * (f64::from(bytes) / 4.0).ceil();

        // The connection breaks.
        let base = cut_off(data(&sent)).await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        let resp = call(&app, path, &body).await;
        assert_eq!(resp.status(), 200);
        let out = resp.into_body().collect().await.unwrap().to_bytes();
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("upstream stream error"), "{out}");
        if path != CHAT {
            assert!(out.contains("fn_a") && !out.contains("fn_b"), "{out}");
            assert!(!out.contains("output_item.done"), "{out}");
        }
        assert_spent(&h, want, &format!("{path}, cut off"));

        // The client leaves.
        let base = upstream(Recorder::default(), data(&sent), true).await;
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        let resp = call(&app, path, &body).await;
        read_until(resp, "fn_a").await;
        assert_spent(&h, want, &format!("{path}, left"));
    }
}

/// A read that completes no frame changes nothing: what was held before it
/// is charged when the reply ends there.
#[tokio::test]
async fn a_read_without_a_whole_frame_keeps_the_held_call_charged() {
    let mut sent = two_calls(true);
    sent.pop();
    for tail in ["data: {\"id\"", ": comment\n\n"] {
        for cut in [true, false] {
            let reads = vec![data(&sent), tail.to_string()];
            let base = spawn(Router::new().fallback(move || {
                let reads = reads.clone();
                async move {
                    let pause = || tokio::time::sleep(std::time::Duration::from_millis(100));
                    let reads = futures::stream::iter(reads).then(move |r| async move {
                        pause().await;
                        Ok(r)
                    });
                    let body = if cut {
                        Body::from_stream(reads.chain(futures::stream::once(async move {
                            pause().await;
                            Err(std::io::Error::other("cut"))
                        })))
                    } else {
                        let open = futures::stream::pending::<Result<String, std::io::Error>>();
                        Body::from_stream(reads.chain(open))
                    };
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(body)
                        .unwrap()
                }
            }))
            .await;
            for path in ["/v1/messages", "/v1/responses"] {
                let h = paid("openai_chat", &base);
                let app = as_key(&h, Some(1000.0));
                let body = prompt(path);
                let resp = call(&app, path, &body).await;
                assert_eq!(resp.status(), 200);
                // To the cut, or until the client leaves well after both reads.
                let wait = std::time::Duration::from_secs(if cut { 10 } else { 1 });
                let all = tokio::time::timeout(wait, resp.into_body().collect()).await;
                assert_eq!(all.is_ok(), cut, "{path}, {tail:?}");
                // `{"x":` and `{"y":"0123456789"}`: 23 bytes.
                let what = format!("{path}, {tail:?}, cut: {cut}");
                assert_spent(&h, input_of(&body) + 2.0 * 6.0, &what);
            }
        }
    }
}

/// The same when the client leaves while the reply is collected for it.
#[tokio::test]
async fn a_collected_reply_left_while_a_call_is_held_is_charged_for_it() {
    let mut sent = two_calls(true);
    sent.pop();
    let path = "/v1/messages";
    let mut body = prompt(path);
    body["stream"] = json!(false);
    let rec = Recorder::default();
    let base = upstream(rec.clone(), data(&sent), true).await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1000.0));
    let left = tokio::time::timeout(std::time::Duration::from_secs(1), call(&app, path, &body));
    assert!(left.await.is_err(), "the reply has not ended");
    assert_eq!(rec.count(), 1);
    assert_spent(&h, input_of(&body) + 2.0 * 6.0, "left a collected reply");
}

/// A provider that reports usage as it goes has counted the held call.
#[tokio::test]
async fn a_held_call_the_provider_reported_is_not_added() {
    let mut sent = two_calls(true);
    sent.pop();
    sent.last_mut().unwrap()["usage"] = json!({"prompt_tokens": 5, "completion_tokens": 7});
    let base = upstream(Recorder::default(), data(&sent), true).await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1000.0));
    let path = "/v1/messages";
    let resp = call(&app, path, &prompt(path)).await;
    read_until(resp, "fn_a").await;
    assert_spent(&h, 5.0 + 2.0 * 7.0, "reported");
}

/// A held image is no output text: its bytes are not estimated as tokens.
#[tokio::test]
async fn a_held_image_is_not_estimated_as_text() {
    let url = format!("data:image/png;base64,{}", "QUJD".repeat(10_000));
    let frames = [
        call_chunk(0, Some("a"), "{\"x\":"),
        chat_chunk(
            json!({"images": [{"type": "image_url", "image_url": {"url": url}}]}),
            Value::Null,
        ),
        chat_chunk(json!({"content": "1234"}), Value::Null),
    ];
    let base = cut_off(data(&frames)).await;
    let h = paid("openai_chat", &base);
    let app = as_key(&h, Some(1e6));
    let body = prompt("/v1/messages");
    let resp = call(&app, "/v1/messages", &body).await;
    assert_eq!(resp.status(), 200);
    resp.into_body().collect().await.unwrap();
    // `{"x":` and the text held behind the image: 9 bytes.
    assert_spent(
        &h,
        input_of(&body) + 2.0 * 3.0,
        "cut off with an image held",
    );
}

/// An upstream that sends each of `frames` on its own, then ends.
async fn one_by_one(frames: Vec<String>) -> String {
    spawn(Router::new().fallback(move || {
        let frames = frames.clone();
        async move {
            let body = futures::stream::iter(frames).then(|f| async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Ok::<_, std::io::Error>(f)
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(body))
                .unwrap()
        }
    }))
    .await
}

/// A usage report covers what was held back as it came: only what is read
/// after it is added, once the held call is handed out.
#[tokio::test]
async fn a_held_call_the_provider_reported_is_not_added_once_released() {
    let mut frames = two_calls(true);
    // The last but one chunk: `b` is whole and held, `a` is not yet closed.
    let at = frames.len() - 2;
    frames[at]["usage"] = json!({"prompt_tokens": 5, "completion_tokens": 7});
    frames.push(chat_chunk(json!({}), json!("tool_calls")));
    let end = "data: [DONE]\n\n".to_string();
    let apart: Vec<String> = frames
        .iter()
        .map(|f| data(std::slice::from_ref(f)))
        .collect();
    for sent in [
        vec![data(&frames) + &end],
        [apart, vec![end.clone()]].concat(),
    ] {
        let chunks = sent.len();
        let base = one_by_one(sent).await;
        for path in ["/v1/messages", "/v1/responses"] {
            for stream in [true, false] {
                let h = paid("openai_chat", &base);
                let app = as_key(&h, Some(1000.0));
                let mut body = prompt(path);
                body["stream"] = json!(stream);
                let resp = call(&app, path, &body).await;
                assert_eq!(resp.status(), 200);
                resp.into_body().collect().await.unwrap();
                // `1}` came after the report: one token.
                let what = format!("{path}, stream: {stream}, {chunks} chunks");
                assert_spent(&h, 5.0 + 2.0 * (7.0 + 1.0), &what);
            }
        }
    }
}

/// A client that leaves while a released call is being written is charged
/// for all of what was read, not only for what it was sent.
#[tokio::test]
async fn a_client_that_leaves_during_a_release_is_charged_for_all_of_it() {
    let frames = two_calls(true);
    let sent = vec![data(&frames[..1]), data(&frames[1..])];
    let base = one_by_one(sent).await;
    for path in ["/v1/messages", "/v1/responses"] {
        let h = paid("openai_chat", &base);
        let app = as_key(&h, Some(1000.0));
        let body = prompt(path);
        let resp = call(&app, path, &body).await;
        // The start of `b`: its arguments are not written yet.
        read_until(resp, "fn_b").await;
        // `{"x":1}` and `{"y":"0123456789"}`: 25 bytes.
        assert_spent(&h, input_of(&body) + 2.0 * 7.0, path);
    }
}
