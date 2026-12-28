//! Headerless `/v1/responses/compact` classification with zero byte loss.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use common::*;
use futures::StreamExt;
use pill_router_proxy::{BodyKind, sniff_body};
use serde_json::{Value, json};

fn cfg(base: &str) -> String {
    format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"

        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    )
}

#[tokio::test]
async fn sniff_handles_split_prefix_and_whitespace() {
    for (chunks, kind) in [
        (vec!["\r\n ", "  ", "\tda", "ta: {}\n\n"], BodyKind::Sse),
        (vec!["", "\n", "{\"a\"", ":1}"], BodyKind::Json),
        (vec![": keepalive\n\n", "data: 1\n\n"], BodyKind::Sse),
        (vec!["[1,2]"], BodyKind::Json),
    ] {
        let expected: Vec<u8> = chunks.concat().into_bytes();
        let s = futures::stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<_, std::io::Error>(Bytes::from(c))),
        );
        let (k, out) = sniff_body(s).await.unwrap();
        assert_eq!(k, kind);
        let got: Vec<u8> = out
            .map(|r| r.unwrap().to_vec())
            .collect::<Vec<_>>()
            .await
            .concat();
        assert_eq!(got, expected);
    }
}

#[tokio::test]
async fn compact_sse_without_content_type_is_replayed_exactly() {
    let rec = Recorder::default();
    let chunks: Vec<String> = vec![
        "\n".into(),
        "  ".into(),
        "eve".into(),
        "nt: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"model\":\"m\"}}\n\n".into(),
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n".into(),
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":7}}}\n\n".into(),
    ];
    let expected = chunks.concat();
    let app = Router::new().route(
        "/v1/responses/compact",
        post({
            let rec = rec.clone();
            let chunks = chunks.clone();
            move |h: HeaderMap, b: Bytes| {
                let chunks = chunks.clone();
                async move {
                    rec.record(&h, &b);
                    // No content-type at all: classification must come from the bytes.
                    chunked(chunks, None)
                }
            }
        }),
    );
    let base = spawn(app).await;
    let h = Harness::new(&cfg(&base));
    let (status, headers, body) = h
        .post(
            "/v1/responses/compact",
            json!({"model": "gpt-6-astra", "input": [{"role": "user", "content": "long history"}]}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);
    assert_eq!(rec.last_body()["model"], "gpt-6-astra");
    let usage =
        h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    assert_eq!(usage[0].input_tokens, 100);
}

#[tokio::test]
async fn compact_json_with_misleading_content_type_is_replayed_exactly() {
    let raw = "\n {\"id\":\"r2\",\"object\":\"response.compaction\",\"output\":[{\"type\":\"compaction\",\"encrypted_content\":\"zzz\"}],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}";
    let app = Router::new().route(
        "/v1/responses/compact",
        post(move || async move {
            chunked(
                vec![raw[..3].to_string(), raw[3..].to_string()],
                Some("text/event-stream"),
            )
        }),
    );
    let base = spawn(app).await;
    let h = Harness::new(&cfg(&base));
    let (status, headers, body) = h
        .post(
            "/v1/responses/compact",
            json!({"model": "gpt-6-astra", "input": "x"}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(body.as_ref(), raw.as_bytes());
}

#[tokio::test]
async fn compact_error_body_fails_over() {
    let bad = Router::new().route(
        "/v1/responses/compact",
        post(|| async {
            chunked(
                vec![
                    "{\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"capacity\"}}"
                        .into(),
                ],
                None,
            )
        }),
    );
    let good_body = "{\"id\":\"ok\",\"output\":[]}";
    let good = Router::new().route(
        "/v1/responses/compact",
        post(move || async move { chunked(vec![good_body.into()], None) }),
    );
    let (b1, b2) = (spawn(bad).await, spawn(good).await);
    let toml = format!(
        r#"
        [[api_providers]]
        id = "bad"
        dialect = "openai_responses"
        base_url = "{b1}/v1"
        [[api_providers]]
        id = "good"
        dialect = "openai_responses"
        base_url = "{b2}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["bad", "good"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, body) = h
        .post(
            "/v1/responses/compact",
            json!({"model": "gpt-6-astra", "input": "x"}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), good_body.as_bytes());
}

/// Without a harness backend, compaction on a harness-only account records
/// the `no_backend` row first, as before web search shared this path.
#[tokio::test]
async fn compact_without_a_backend_records_no_backend_first() {
    let h = Harness::new(
        r#"
        [[accounts]]
        id = "cx"
        provider = "codex"
        [[models]]
        model = "gpt-explicit"
        [[models.tiers]]
        target = { kind = "subscription_pool", provider = "codex" }
        "#,
    );
    let (status, _, body) = h
        .post(
            "/v1/responses/compact",
            json!({"model": "gpt-explicit", "input": "x"}),
        )
        .await;
    let text = String::from_utf8_lossy(&body);
    assert_eq!(status, 503, "{text}");
    assert!(
        text.contains("no subscription backend configured"),
        "{text}"
    );
    let errs = h.db.recent_errors(10).unwrap();
    assert!(
        errs.iter()
            .any(|e| e.kind == "no_backend" && e.target.as_deref() == Some("acct:cx")),
        "{:?}",
        errs.iter().map(|e| &e.kind).collect::<Vec<_>>()
    );
}

/// A provider's compaction reply, spaced as no encoder of ours would.
const COMPACTED: &str = "{ \"id\":\"r\",  \"object\":\"response.compaction\", \"output\":[{\"type\":\"compaction\",\"encrypted_content\":\"zzz\"}],\"usage\":{\"input_tokens\":5,\"output_tokens\":1} }";

/// A Responses upstream that answers a compaction with [`COMPACTED`], and
/// what it was sent.
async fn upstream() -> (String, Recorder) {
    let rec = Recorder::default();
    let answer = |body: &'static str| {
        let rec = rec.clone();
        post(move |h: HeaderMap, b: Bytes| async move {
            rec.record(&h, &b);
            chunked(vec![body.into()], Some("application/json"))
        })
    };
    let turn = r#"{"id":"r","object":"response","status":"completed","model":"up-astra","output":[{"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"a cat"}]}],"usage":{"input_tokens":5,"output_tokens":1}}"#;
    let base = spawn(
        Router::new()
            .route("/v1/responses/compact", answer(COMPACTED))
            .route("/v1/responses", answer(turn)),
    )
    .await;
    (base, rec)
}

/// An [`upstream`] with these `transforms` that serves "gpt-6-astra" as
/// "up-astra".
async fn renaming(transforms: &str) -> (Harness, Recorder) {
    let (base, rec) = upstream().await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{base}/v1"
        model_aliases = {{ "gpt-6-astra" = "up-astra" }}
        transforms = {transforms}
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    ));
    (h, rec)
}

/// An image server, and how often it was asked.
async fn cat() -> (String, Recorder) {
    let rec = Recorder::default();
    let image = get({
        let rec = rec.clone();
        move |h: HeaderMap| async move {
            rec.record(&h, &Bytes::new());
            (
                [("content-type", "image/png")],
                b"\x89PNG\r\n\x1a\n".to_vec(),
            )
        }
    });
    let base = spawn(Router::new().route("/cat.png", image)).await;
    (format!("{base}/cat.png"), rec)
}

/// A request with an effort and a remote image.
fn about(image_url: &str) -> Value {
    json!({"model": "gpt-6-astra", "reasoning": {"effort": "high"}, "user": "u",
    "input": [{"role": "user", "content": [
        {"type": "input_text", "text": "what is it"},
        {"type": "input_image", "image_url": image_url}
    ]}]})
}

/// A compaction is never rebuilt, whatever the provider's transforms: only
/// `model` changes and a dropped field goes. A turn there is, for its images.
#[tokio::test]
async fn a_compaction_goes_as_sent_to_a_provider_that_inlines_images() {
    for (transforms, dropped) in [
        ("{}", None),
        ("{ inline_remote_images = true }", None),
        ("{ drop_fields = [\"user\"] }", Some("user")),
        (
            "{ inline_remote_images = true, drop_fields = [\"user\"] }",
            Some("user"),
        ),
    ] {
        let (url, fetched) = cat().await;
        let (h, rec) = renaming(transforms).await;
        let body = about(&url);
        let (status, headers, reply) = h.post("/v1/responses/compact", body.clone()).await;
        let reply = String::from_utf8_lossy(&reply);
        assert_eq!(status, 200, "{transforms}: {reply}");
        assert_eq!(headers["content-type"], "application/json", "{transforms}");
        assert_eq!(reply, COMPACTED, "{transforms}");
        let mut want = body.clone();
        want["model"] = json!("up-astra");
        if let Some(field) = dropped {
            want.as_object_mut().unwrap().remove(field);
        }
        assert_eq!(rec.last_body(), want, "{transforms}");
        assert_eq!(fetched.count(), 0, "{transforms}");

        let inlines = transforms.contains("inline");
        let (status, _, reply) = h.post("/v1/responses", body).await;
        let reply = String::from_utf8_lossy(&reply);
        assert_eq!(status, 200, "{transforms}: {reply}");
        let sent = rec.last_body()["input"][0]["content"][1]["image_url"].clone();
        let want = if inlines {
            "data:image/png;base64,iVBORw0KGgo="
        } else {
            url.as_str()
        };
        assert_eq!(sent, want, "{transforms}");
        assert_eq!(fetched.count(), usize::from(inlines), "{transforms}");
    }
}

/// Input items only a passed-through body keeps.
fn passthrough_only() -> [Value; 3] {
    [
        json!({"type": "compaction", "encrypted_content": "opaque"}),
        json!({"type": "item_reference", "id": "msg_1"}),
        json!({"type": "reasoning", "id": "rs_1", "summary": []}),
    ]
}

/// A provider that inlines images could not take its own `compaction` item
/// back in the next turn, which is rebuilt. So what bars it from a turn bars
/// it from a compaction, before the client gives its history up.
#[tokio::test]
async fn a_compaction_a_rebuilt_turn_could_not_hold_is_refused_before_it_is_sent() {
    let (h, rec) = renaming("{ inline_remote_images = true }").await;
    for item in passthrough_only() {
        let body = json!({"model": "gpt-6-astra",
            "input": [item, {"role": "user", "content": "x"}]});
        for path in ["/v1/responses", "/v1/responses/compact"] {
            let (status, _, reply) = h.post(path, body.clone()).await;
            let reply = String::from_utf8_lossy(&reply);
            assert_eq!(status, 400, "{path} {body}: {reply}");
            assert!(reply.contains("unsupported_input_modality"), "{reply}");
            assert_eq!(rec.count(), 0, "{path} {body}");
        }
    }
}

/// Such a compaction goes to the next provider that takes turns as sent.
#[tokio::test]
async fn a_compaction_skips_a_provider_that_inlines_images_for_a_plain_one() {
    let (inlining, skipped) = upstream().await;
    let (plain, served) = upstream().await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "inlining"
        dialect = "openai_responses"
        base_url = "{inlining}/v1"
        transforms = {{ inline_remote_images = true }}
        [[api_providers]]
        id = "plain"
        dialect = "openai_responses"
        base_url = "{plain}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["inlining"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["plain"] }}
        "#
    ));
    for (i, item) in passthrough_only().into_iter().enumerate() {
        let body = json!({"model": "gpt-6-astra",
            "input": [item, {"role": "user", "content": "x"}]});
        let (status, _, reply) = h.post("/v1/responses/compact", body.clone()).await;
        let reply = String::from_utf8_lossy(&reply);
        assert_eq!(status, 200, "{body}: {reply}");
        assert_eq!(reply, COMPACTED, "{body}");
        assert_eq!(served.count(), i + 1, "{body}");
        assert_eq!(served.last_body(), body);
        assert_eq!(skipped.count(), 0, "{body}");
    }
}

/// A session bound to a provider that cannot take a compaction: the next one
/// serves it, and the reply says the session's own target failed over.
#[tokio::test]
async fn a_compaction_moves_a_session_off_a_provider_that_cannot_take_it() {
    let anthropic = spawn(Router::new().route(
        "/v1/messages",
        post(|| async { sse(anthropic_text_sse("hi")) }),
    ))
    .await;
    let (responses, rec) = upstream().await;
    let h = Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{anthropic}"
        [[api_providers]]
        id = "oa"
        dialect = "openai_responses"
        base_url = "{responses}/v1"
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["an"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["oa"] }}
        "#
    ));
    let body = json!({"model": "gpt-6-astra", "input": [{"role": "user", "content": "x"}]});
    let session = [("session-id", "compact-session-0123456789")];
    let ask = |path| h.post_with(path, body.clone(), &session);
    let (status, _, _) = ask("/v1/responses").await;
    assert_eq!((status.as_u16(), rec.count()), (200, 0));
    let (status, headers, reply) = ask("/v1/responses/compact").await;
    assert_eq!(status, 200);
    assert_eq!(reply, COMPACTED);
    assert_eq!(
        headers["x-pill-router-route-switch-reason"],
        "failover_attempt_error"
    );
}
