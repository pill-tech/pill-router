//! A Responses API provider that cannot fetch images
//! (`inline_remote_images`) gets the client's own body, with each remote image
//! inlined where it is.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use common::*;
use serde_json::{Value, json};

const MODEL: &str = "gpt-6-astra";
const INLINE: &str = "transforms = { inline_remote_images = true }";
const TURN: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";

/// The image at `/{n}.png` of [`images`]: `n` bytes, or a 404 for 0.
fn png(n: usize) -> Vec<u8> {
    let mut body = b"\x89PNG\r\n\x1a\n".to_vec();
    body.resize(n, b'x');
    body
}

fn data_url(n: usize) -> String {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(png(n));
    format!("data:image/png;base64,{data}")
}

/// An image server ([`png`]), and how often it was asked.
async fn images() -> (String, Recorder) {
    let rec = Recorder::default();
    let image = get({
        let rec = rec.clone();
        move |Path(name): Path<String>, h: HeaderMap| async move {
            rec.record(&h, &Bytes::new());
            let n: usize = name.trim_end_matches(".png").parse().unwrap();
            let status = if n == 0 { 404 } else { 200 };
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            (status, [("content-type", "image/png")], png(n))
        }
    });
    let base = spawn(Router::new().route("/{name}", image)).await;
    (base, rec)
}

/// An upstream on this wire that answers any request, or fails each.
async fn upstream(dialect: &str, fails: bool) -> (String, Recorder) {
    let rec = Recorder::default();
    let reply = match dialect {
        "openai_responses" => json!({"id": "r", "object": "response", "status": "completed",
            "model": MODEL, "output": [{"type": "message", "id": "m", "role": "assistant",
                "content": [{"type": "output_text", "text": "a cat"}]}],
            "usage": {"input_tokens": 5, "output_tokens": 1}}),
        "openai_chat" => json!({"id": "c", "object": "chat.completion", "model": MODEL,
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "a cat"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}}),
        "gemini_native" => json!({"candidates": [{"finishReason": "STOP",
                "content": {"role": "model", "parts": [{"text": "a cat"}]}}],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}}),
        other => panic!("{other}"),
    };
    let app = Router::new().fallback(post({
        let rec = rec.clone();
        move |h: HeaderMap, b: Bytes| async move {
            rec.record(&h, &b);
            if fails {
                json_resp(
                    500,
                    json!({"error": {"message": "boom", "type": "server_error"}}),
                )
            } else {
                json_resp(200, reply)
            }
        }
    }));
    (spawn(app).await, rec)
}

/// A route that tries these providers in order: each a dialect, a base URL
/// and more lines of its table. `top`: more top-level lines.
fn route(providers: &[(&str, &str, &str)], top: &str) -> Harness {
    let (mut tables, mut tiers) = (String::new(), String::new());
    for (i, (dialect, base, more)) in providers.iter().enumerate() {
        tables += &format!(
            "[[api_providers]]\nid = \"p{i}\"\ndialect = \"{dialect}\"\nbase_url = \"{base}\"\n{more}\n"
        );
        tiers += &format!(
            "[[models.tiers]]\ntarget = {{ kind = \"api_provider_pool\", providers = [\"p{i}\"] }}\n"
        );
    }
    Harness::new(&format!(
        "{top}\n{tables}[[models]]\nmodel = \"{MODEL}\"\n{tiers}"
    ))
}

/// A body with the image `url` at each place a Responses body can hold one.
fn places(url: &Value) -> Vec<Value> {
    let part = json!({"type": "input_image", "image_url": url, "detail": "high", "x_id": "i1"});
    let list = json!([{"type": "input_text", "text": "see"}, part]);
    let call = |kind: &str, output: &Value| {
        json!({"input": [
            {"role": "user", "content": "q"},
            {"type": kind, "id": "o1", "call_id": "c1", "output": output}]})
    };
    let with = |k: &str, v: Value| {
        let mut body = json!({"input": [{"role": "user", "content": "q"}]});
        body[k] = v;
        body
    };
    let mut all = vec![
        with("input", json!([part])),
        call("function_call_output", &list),
        call("custom_tool_call_output", &list),
        call("future_tool_output", &list),
        call(
            "computer_call_output",
            &json!({"type": "computer_screenshot", "image_url": url, "detail": "high"}),
        ),
        with("instructions", list.clone()),
        with(
            "instructions",
            json!([{"type": "message", "role": "developer", "id": "m1", "content": list}]),
        ),
        with(
            "prompt",
            json!({"id": "pmpt_1", "variables": {"a": "x", "b": part}}),
        ),
        with(
            "prompt",
            json!({"id": "pmpt_1", "variables": {"b": [part]}}),
        ),
    ];
    for role in ["user", "assistant", "system", "developer"] {
        all.push(with(
            "input",
            json!([{"role": role, "id": "m1", "content": list}]),
        ));
    }
    for body in &mut all {
        body["model"] = json!(MODEL);
    }
    all
}

/// Every remote image is inlined where it is, in the form its URL came in, in
/// a turn and in a compaction; not a byte of meaning around it changes.
#[tokio::test]
async fn every_remote_image_is_inlined_where_it_is() {
    let (files, gets) = images().await;
    let (base, rec) = upstream("openai_responses", false).await;
    let h = route(&[("openai_responses", &base, INLINE)], "");
    let url = format!("{files}/40.png");
    let forms = |url: &str| [json!(url), json!({"url": url, "x": 1})];
    let mut sent = 0;
    for (remote, inline) in forms(&url).iter().zip(&forms(&data_url(40))) {
        for (body, want) in places(remote).into_iter().zip(places(inline)) {
            for path in [TURN, COMPACT] {
                let (status, _, reply) = h.post(path, body.clone()).await;
                let reply = String::from_utf8_lossy(&reply);
                assert_eq!(status, 200, "{path} {body}: {reply}");
                assert_eq!(rec.last_body(), want, "{path} {body}");
                sent += 1;
                assert_eq!((rec.count(), gets.count()), (sent, sent), "{path} {body}");
            }
        }
    }
}

/// What is no remote image goes as sent, as to any provider.
#[tokio::test]
async fn all_else_goes_as_sent() {
    let (files, gets) = images().await;
    let (base, rec) = upstream("openai_responses", false).await;
    let more = format!(
        "{INLINE}\nfile_ids = true\ninput_modalities = {{ \"*\" = [\"image\", \"pdf\", \"file\"] }}"
    );
    let h = route(&[("openai_responses", &base, &more)], "");
    let url = format!("{files}/40.png");
    let user = |part: Value| json!([{"role": "user", "content": [part]}]);
    let image = |k: &str, v: Value| {
        let mut part = json!({"type": "input_image", "detail": "auto"});
        part[k] = v;
        user(part)
    };
    let mut bodies: Vec<Value> = [
        json!("q"),
        json!([{"type": "message", "role": "user", "content": "q"}]),
        json!([{"type": "compaction", "encrypted_content": "zzz"}, {"role": "user", "content": "q"}]),
        json!([{"type": "reasoning", "id": "rs_1", "summary": []}, {"role": "user", "content": "q"}]),
        json!([{"type": "item_reference", "id": "msg_1"}]),
        image("image_url", json!(data_url(40))),
        image("image_url", json!({"url": data_url(40)})),
        image("image_url", json!("DATA:image/svg+xml,<svg/>")),
        image("image_url", json!(" ")),
        image("image_url", Value::Null),
        image("file_id", json!("file_1")),
        user(json!({"type": "input_file", "file_url": "https://example.com/a.pdf"})),
        user(json!({"type": "future_part", "image_url": url})),
    ]
    .into_iter()
    .map(|input| json!({"model": MODEL, "input": input}))
    .collect();
    bodies.push(
        json!({"model": MODEL, "input": "q", "store": true, "include": [],
        "reasoning": {"effort": "low", "summary": "auto"}, "previous_response_id": "resp_1",
        "tools": [{"type": "image_generation", "input_image_mask": {"image_url": url}}]}),
    );
    for body in bodies {
        for path in [TURN, COMPACT] {
            let (status, _, reply) = h.post(path, body.clone()).await;
            let reply = String::from_utf8_lossy(&reply);
            assert_eq!(status, 200, "{path} {body}: {reply}");
            assert_eq!(rec.last_body(), body, "{path}");
        }
    }
    assert_eq!(gets.count(), 0);
}

/// An image is fetched once in a request, however many copies the body holds
/// and whichever form the next target of the route is sent.
#[tokio::test]
async fn an_image_is_fetched_once_across_targets_of_different_wires() {
    let responses = "openai_responses";
    for (first, second) in [
        (responses, "gemini_native"),
        ("gemini_native", responses),
        (responses, "openai_chat"),
        ("openai_chat", responses),
        (responses, responses),
    ] {
        let at = format!("{first} then {second}");
        let (files, gets) = images().await;
        let (failing, failed) = upstream(first, true).await;
        let (base, served) = upstream(second, false).await;
        let more = |d: &str| if d == "gemini_native" { "" } else { INLINE };
        let h = route(
            &[
                (first, &failing, more(first)),
                (second, &base, more(second)),
            ],
            "",
        );
        let image =
            |n: usize| json!({"type": "input_image", "image_url": format!("{files}/{n}.png")});
        let body = json!({"model": MODEL, "input": [
            {"role": "user", "content": [image(40), image(41), image(40)]},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [image(41)]}]});
        let (status, _, reply) = h.post(TURN, body).await;
        let reply = String::from_utf8_lossy(&reply);
        assert_eq!(status, 200, "{at}: {reply}");
        for rec in [&failed, &served] {
            let sent = rec.last_body().to_string();
            assert!(!sent.contains(&files), "{at}: {sent}");
            for n in [40, 41] {
                let url = data_url(n);
                let (_, data) = url.split_once(',').unwrap();
                assert_eq!(sent.matches(data).count(), 2, "{at}: {sent}");
            }
        }
        assert_eq!(gets.count(), 2, "{at}");
    }
}

/// What cannot be inlined ends the request before the upstream is asked, with
/// no lock on the provider: over the size limit a 413, else a 400.
#[tokio::test]
async fn an_image_that_cannot_be_inlined_is_the_clients_error() {
    let (files, gets) = images().await;
    let (base, rec) = upstream("openai_responses", false).await;
    let small = "[server]\nmax_body_bytes = 4096\n";
    let own = format!("{files}/10.png");
    let (big, half) = (format!("{files}/3100.png"), format!("{files}/1600.png"));
    let missing = format!("{files}/0.png");
    let private = "http://169.254.169.254/a.png";
    for (top, urls, status, says, fetches) in [
        (small, vec![big.as_str()], 413, "input_too_large", 1),
        // Each copy counts.
        (small, vec![half.as_str(); 2], 413, "input_too_large", 1),
        ("", vec![own.as_str(); 17], 400, "more than 16", 1),
        ("", vec![private], 400, "image prefetch failed", 0),
        (
            "",
            vec!["ftp://example.com/a.png"],
            400,
            "image prefetch failed",
            0,
        ),
        ("", vec!["cat.png"], 400, "image prefetch failed", 0),
        ("", vec![missing.as_str()], 400, "image prefetch failed", 1),
    ] {
        for path in [TURN, COMPACT] {
            let h = route(&[("openai_responses", &base, INLINE)], top);
            let parts: Vec<Value> = urls
                .iter()
                .map(|url| json!({"type": "input_image", "image_url": url}))
                .collect();
            let body = json!({"model": MODEL, "input": [{"role": "user", "content": parts}]});
            let before = gets.count();
            let (got, _, reply) = h.post(path, body.clone()).await;
            let reply = String::from_utf8_lossy(&reply);
            assert_eq!(got, status, "{path} {body}: {reply}");
            assert!(reply.contains(says), "{path} {body}: {reply}");
            assert!(!reply.contains(".png"), "{path}: {reply}");
            assert_eq!(gets.count() - before, fetches, "{path} {body}");
            let locks = h.router.locks().snapshot(h.router.now());
            assert!(locks.is_empty(), "{path} {body}: {locks:?}");
        }
    }
    assert_eq!(rec.count(), 0);
}

/// A web search is no turn: its body goes as sent.
#[tokio::test]
async fn a_web_search_keeps_its_urls() {
    let (files, gets) = images().await;
    let (base, rec) = upstream("openai_responses", false).await;
    let h = route(&[("openai_responses", &base, INLINE)], "");
    let body = json!({"id": "s", "model": MODEL, "commands": {"search_query": [{"q": "x"}]},
        "input": [{"role": "user", "content": [
            {"type": "input_image", "image_url": format!("{files}/40.png")}]}]});
    let (status, _, reply) = h.post("/v1/alpha/search", body.clone()).await;
    let reply = String::from_utf8_lossy(&reply);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(rec.last_body(), body);
    assert_eq!(gets.count(), 0);
}
