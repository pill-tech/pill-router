//! Headerless `/v1/responses/compact` classification with zero byte loss.

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_proxy::{BodyKind, sniff_body};
use serde_json::json;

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
