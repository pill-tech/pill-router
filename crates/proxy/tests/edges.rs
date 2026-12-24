//! Image prefetch SSRF safety, image generation, models listing, per-key auth, route test.

mod common;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request};
use axum::routing::{get, post};
use common::*;
use pill_router_core::CallerIdentity;
use pill_router_core::storage::NewApiKey;
use pill_router_proxy::{ImageFetcher, PrefetchError};
use serde_json::{Value, json};

#[tokio::test]
async fn prefetch_rejects_unsafe_destinations() {
    let f = ImageFetcher::default();
    assert!(matches!(
        f.fetch_base64("file:///etc/passwd").await,
        Err(PrefetchError::Scheme(_))
    ));
    assert!(matches!(
        f.fetch_base64("gopher://example.com/x").await,
        Err(PrefetchError::Scheme(_))
    ));
    for u in [
        "http://127.0.0.1/x.png",
        "http://10.1.2.3/x.png",
        "http://192.168.0.5/x.png",
        "http://172.16.0.1/x.png",
        "http://169.254.169.254/latest/meta-data",
        "http://100.64.0.10/x.png",
        "http://[::1]/x.png",
        "http://[fe80::1]/x.png",
        "http://[fd00::1]/x.png",
        "http://[::ffff:127.0.0.1]/x.png",
        "http://0.0.0.0/x.png",
        "http://localhost/x.png",
        // NAT64, 6to4, site-local and IPv4-compatible forms of private addresses.
        "http://[64:ff9b::a9fe:a9fe]/x.png",
        "http://[64:ff9b::7f00:1]/x.png",
        "http://[2002:7f00:1::1]/x.png",
        "http://[2002:a9fe:a9fe::1]/x.png",
        "http://[fec0::1]/x.png",
        "http://[::7f00:1]/x.png",
    ] {
        let r = f.fetch_base64(u).await;
        assert!(
            matches!(r, Err(PrefetchError::PrivateAddress(_))),
            "{u}: {r:?}"
        );
    }
}

#[tokio::test]
async fn prefetch_inlines_with_size_limit_when_allowed() {
    let img = vec![0x89u8, b'P', b'N', b'G', 1, 2, 3, 4];
    let big = vec![0u8; 4096];
    let app = Router::new()
        .route(
            "/img.png",
            get({
                let img = img.clone();
                move || {
                    let img = img.clone();
                    async move { ([("content-type", "image/png")], img) }
                }
            }),
        )
        .route(
            "/big.png",
            get(move || {
                let big = big.clone();
                async move { ([("content-type", "image/png")], big) }
            }),
        );
    let base = spawn(app).await;
    let f = ImageFetcher {
        allow_private: true,
        max_bytes: 1024,
        ..Default::default()
    };
    let (mt, data) = f.fetch_base64(&format!("{base}/img.png")).await.unwrap();
    assert_eq!(mt, "image/png");
    use base64::Engine;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap(),
        img
    );
    assert!(matches!(
        f.fetch_base64(&format!("{base}/big.png")).await,
        Err(PrefetchError::TooLarge(1024))
    ));
}

#[tokio::test]
async fn prefetch_refuses_non_images_and_reads_generic_types_from_the_bytes() {
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    let route = |ct: Option<&'static str>, body: Vec<u8>| {
        get(move || {
            let body = body.clone();
            async move {
                let mut r = axum::response::Response::new(Body::from(body));
                if let Some(ct) = ct {
                    r.headers_mut().insert("content-type", ct.parse().unwrap());
                }
                r
            }
        })
    };
    let app = Router::new()
        .route(
            "/login",
            route(
                Some("text/html; charset=utf-8"),
                b"<!doctype html>".to_vec(),
            ),
        )
        .route(
            "/json",
            route(Some("application/json"), br#"{"error":"sign in"}"#.to_vec()),
        )
        .route("/png-as-text", route(Some("text/plain"), png.clone()))
        .route("/png-as-json", route(Some("application/json"), png.clone()))
        .route(
            "/short-text",
            route(Some("text/plain"), b"\xff\xd8".to_vec()),
        )
        .route(
            "/big-html",
            route(Some("text/html"), {
                let mut page = b"<!doctype html>".to_vec();
                page.resize(5_000, b' ');
                page
            }),
        )
        .route(
            "/big-png-as-text",
            route(Some("text/plain"), {
                let mut big = png.clone();
                big.resize(5_000, 0);
                big
            }),
        )
        .route(
            "/octet",
            route(Some("application/octet-stream"), png.clone()),
        )
        .route("/none", route(None, png.clone()))
        .route("/none-text", route(None, b"plain words".to_vec()))
        .route(
            "/upper",
            route(Some("Image/WEBP"), b"RIFF\0\0\0\0WEBP".to_vec()),
        )
        .route("/svg", route(Some("image/svg+xml"), b"<svg/>".to_vec()))
        .route("/jpg", route(Some("image/jpg"), vec![1u8, 2, 3]))
        .route("/mislabelled", route(Some("image/jpeg"), png.clone()))
        .route(
            "/html-as-png",
            route(Some("image/png"), b"<!doctype html>".to_vec()),
        );
    let base = spawn(app).await;
    let f = ImageFetcher {
        allow_private: true,
        ..Default::default()
    };
    let fetch = |p: &str| {
        let (f, u) = (&f, format!("{base}{p}"));
        async move { f.fetch_base64(&u).await }
    };
    // An HTML login page or JSON is never sent upstream as an image.
    assert_eq!(
        fetch("/login").await,
        Err(PrefetchError::NotAnImage("text/html".into()))
    );
    assert_eq!(
        fetch("/json").await,
        Err(PrefetchError::NotAnImage("application/json".into()))
    );
    // Under any other type, image bytes still decide: a real PNG served as
    // `text/plain` (or mislabelled JSON) gets through as `image/png`.
    assert_eq!(fetch("/png-as-text").await.unwrap().0, "image/png");
    assert_eq!(fetch("/png-as-json").await.unwrap().0, "image/png");
    assert_eq!(
        fetch("/short-text").await,
        Err(PrefetchError::NotAnImage("text/plain".into()))
    );
    // The first bytes are judged before the size: an HTML page larger than the
    // cap is still `NotAnImage`, while a PNG over it is `TooLarge`.
    let small = ImageFetcher {
        allow_private: true,
        max_bytes: 1_000,
        ..Default::default()
    };
    assert_eq!(
        small.fetch_base64(&format!("{base}/big-html")).await,
        Err(PrefetchError::NotAnImage("text/html".into()))
    );
    assert_eq!(
        small.fetch_base64(&format!("{base}/big-png-as-text")).await,
        Err(PrefetchError::TooLarge(1_000))
    );
    // A generic or missing type is read from the bytes.
    assert_eq!(fetch("/octet").await.unwrap().0, "image/png");
    assert_eq!(fetch("/none").await.unwrap().0, "image/png");
    assert_eq!(
        fetch("/none-text").await,
        Err(PrefetchError::NotAnImage("no content type".into()))
    );
    assert_eq!(fetch("/upper").await.unwrap().0, "image/webp");
    // SVG and markup under an image type are refused; the bytes beat a wrong
    // label; `image/jpg` is read as `image/jpeg`.
    assert_eq!(
        fetch("/svg").await,
        Err(PrefetchError::NotAnImage("image/svg+xml".into()))
    );
    assert_eq!(
        fetch("/html-as-png").await,
        Err(PrefetchError::NotAnImage("image/png".into()))
    );
    assert_eq!(fetch("/mislabelled").await.unwrap().0, "image/png");
    assert_eq!(fetch("/jpg").await.unwrap().0, "image/jpeg");
}

#[tokio::test]
async fn prefetch_stops_reading_at_the_total_budget() {
    use pill_router_proxy::canonical::{
        CanonMessage, CanonicalRequest, ContentPart, ImageSource, Role,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // `/big` streams 3,000 bytes in paced 100-byte chunks with no
    // Content-Length, counting what it has produced.
    let sent = Arc::new(AtomicUsize::new(0));
    let big = {
        let sent = sent.clone();
        get(move || {
            let sent = sent.clone();
            async move {
                let chunks = futures::stream::unfold(0usize, move |i| {
                    let sent = sent.clone();
                    async move {
                        if i == 30 {
                            return None;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        sent.fetch_add(100, Ordering::SeqCst);
                        Some((Ok::<_, std::io::Error>(Bytes::from(vec![7u8; 100])), i + 1))
                    }
                });
                let mut r = axum::response::Response::new(Body::from_stream(chunks));
                r.headers_mut()
                    .insert("content-type", "image/png".parse().unwrap());
                r
            }
        })
    };
    let app = Router::new()
        .route(
            "/small",
            get(|| async { ([("content-type", "image/png")], vec![7u8; 600]) }),
        )
        .route("/big", big);
    let base = spawn(app).await;
    let req = |paths: &[&str]| CanonicalRequest {
        messages: vec![CanonMessage {
            role: Role::User,
            content: paths
                .iter()
                .map(|p| ContentPart::Image {
                    source: ImageSource::Url {
                        url: format!("{base}{p}"),
                    },
                })
                .collect(),
        }],
        ..Default::default()
    };
    let f = ImageFetcher {
        allow_private: true,
        max_bytes: 1_000,
        max_total_bytes: 1_000,
        ..Default::default()
    };
    // One 600-byte image fits.
    assert_eq!(f.inline_images(&mut req(&["/small"])).await, Ok(1));
    // After it, only 400 bytes are left: the stream is cut there, at the
    // total, not after the 1,000-byte per-image cap (`TooLarge`).
    assert_eq!(
        f.inline_images(&mut req(&["/small", "/big"])).await,
        Err(PrefetchError::TotalTooLarge(1_000))
    );
    // Give a server that kept going time to show it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let produced = sent.load(Ordering::SeqCst);
    assert!(
        produced < 1_000,
        "{produced} bytes produced: reading went on past the 400 left"
    );

    // A single image over the per-image cap is still that error.
    let small = ImageFetcher {
        max_bytes: 500,
        max_total_bytes: 10_000,
        ..f
    };
    assert_eq!(
        small.inline_images(&mut req(&["/big"])).await,
        Err(PrefetchError::TooLarge(500))
    );
}

#[tokio::test]
async fn prefetch_errors_never_carry_the_image_url() {
    // A port nothing listens on: the connection is refused.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let f = ImageFetcher {
        allow_private: true,
        ..Default::default()
    };
    let url = format!(
        "http://127.0.0.1:{port}/cat.png?X-Amz-Signature=sekrit-sig-0001&X-Goog-Signature=sekrit-sig-0002"
    );
    let err = f.fetch_base64(&url).await.unwrap_err();
    assert!(matches!(err, PrefetchError::Fetch(_)), "{err:?}");
    let text = err.to_string();
    for leak in ["sekrit", "Signature", "cat.png"] {
        assert!(!text.contains(leak), "{leak} in {text:?}");
    }
}

#[tokio::test]
async fn inline_remote_images_transform_sends_base64_upstream() {
    let img_app = Router::new().route(
        "/cat.jpg",
        get(|| async { ([("content-type", "image/jpeg")], vec![1u8, 2, 3]) }),
    );
    let img_base = spawn(img_app).await;
    let rec = Recorder::default();
    let up = Router::new().route(
        "/v1/chat/completions",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(200, json!({"id": "c", "choices": [{"message": {"content": "a cat"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}}))
                }
            }
        }),
    );
    let base = spawn(up).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "p"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        [api_providers.transforms]
        inline_remote_images = true
        enforce_service_tier = "default"
        drop_fields = ["user"]
        [[models]]
        model = "gpt-6-astra"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["p"] }}
        "#
    );
    let h = Harness::new(&toml);
    let (status, _, out) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gpt-6-astra", "user": "someone", "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is it"},
                {"type": "image_url", "image_url": {"url": format!("{img_base}/cat.jpg")}}
            ]}]}),
        )
        .await;
    assert_eq!(status, 200);
    let b = rec.last_body();
    assert_eq!(
        b["messages"][0]["content"][1]["image_url"]["url"],
        "data:image/jpeg;base64,AQID"
    );
    assert_eq!(b["service_tier"], "default");
    assert!(b.get("user").is_none());
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "a cat");
}

#[tokio::test]
async fn image_generation_routes_through_model_route() {
    let rec = Recorder::default();
    let up = Router::new().route(
        "/v1/images/generations",
        post({
            let rec = rec.clone();
            move |h: HeaderMap, b: Bytes| {
                let rec = rec.clone();
                async move {
                    rec.record(&h, &b);
                    json_resp(200, json!({"created": 1, "data": [{"b64_json": "aW1n"}]}))
                }
            }
        }),
    );
    let base = spawn(up).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "img"
        dialect = "openai_chat"
        base_url = "{base}/v1"
        model_aliases = {{ "pill-image" = "upstream-image-1" }}
        [api_providers.pricing]
        per_image = 0.04
        [[models]]
        model = "pill-image"
        image_generation = true
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["img"] }}
        [[models]]
        model = "text-only"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["img"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("img", "sk-image-key-00001");
    let (status, _, out) = h
        .post(
            "/v1/images/generations",
            json!({"model": "pill-image", "prompt": "a pill"}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&out).unwrap()["data"][0]["b64_json"],
        "aW1n"
    );
    assert_eq!(rec.last_body()["model"], "upstream-image-1");
    assert_eq!(
        rec.last_headers()["authorization"],
        "Bearer sk-image-key-00001"
    );
    let usage =
        h.db.usage_since(chrono::Utc::now() - chrono::Duration::hours(1))
            .unwrap();
    assert!((usage[0].actual_api_usd - 0.04).abs() < 1e-9);
    let (status, _, _) = h
        .post(
            "/v1/images/generations",
            json!({"model": "text-only", "prompt": "x"}),
        )
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn models_listing_route_test_and_per_key_allowlist_and_spend() {
    let up = Router::new().route(
        "/v1/messages",
        post(|| async { sse(anthropic_text_sse("ok")) }),
    );
    let base = spawn(up).await;
    let toml = format!(
        r#"
        [[api_providers]]
        id = "p"
        dialect = "anthropic_messages"
        base_url = "{base}"
        [api_providers.pricing]
        input_per_mtok = 1000000.0
        [[models]]
        model = "claude-opus-5-5"
        aliases = ["opus"]
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["p"] }}
        [[models]]
        model = "other-model"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["p"] }}
        "#
    );
    let h = Harness::new(&toml);
    h.add_key("p", "sk-provider-secret-99");
    let (status, _, body) = h.get("/v1/models").await;
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["claude-opus-5-5", "other-model"]);
    assert_eq!(v["data"][0]["health"]["available"], true);
    assert!(!String::from_utf8_lossy(&body).contains("sk-provider-secret-99"));

    let report = pill_router_proxy::route_test(&h.state, "opus", Some("s1")).await;
    assert!(report.ok);
    assert_eq!(report.selected.as_deref(), Some("api:p"));
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("sk-provider-secret-99")
    );

    // Per-key allowlist + spend accounting through a request extension.
    let (rec, _plain) =
        h.db.create_api_key(&NewApiKey {
            name: "ci".into(),
            allowed_models: vec!["claude-opus-5-5".into()],
            ..Default::default()
        })
        .unwrap();
    let caller = CallerIdentity {
        api_key_id: Some(rec.id.clone()),
        allowed_models: rec.allowed_models.clone(),
        private: false,
    };
    let app = h.app.clone().layer(axum::Extension(caller));
    // The listing follows the allowlist and names no target.
    let (s, hdrs, body) = send(
        app.clone(),
        Request::get("/v1/models").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(hdrs["cache-control"], "no-store");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"][0]["id"], "claude-opus-5-5");
    assert_eq!(v["data"][0]["aliases"], json!([]));
    assert!(v["data"][0]["health"].get("selected").is_none());
    assert!(!String::from_utf8_lossy(&body).contains("api:p"));
    let mk = |model: &str| {
        Request::post("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"model": model, "max_tokens": 4, "stream": true, "messages": [{"role": "user", "content": "x"}]}).to_string(),
            ))
            .unwrap()
    };
    let (s, _, _) = send(app.clone(), mk("other-model")).await;
    assert_eq!(s, 403);
    let (s, _, _) = send(app.clone(), mk("claude-opus-5-5")).await;
    assert_eq!(s, 200);
    let spent = h.db.list_api_keys().unwrap()[0].spent_usd;
    // 10 input tokens at $1/token plus cached reads
    assert!(spent >= 10.0, "spent {spent}");
}

#[tokio::test]
async fn graceful_drain_waits_for_streams() {
    let h = Harness::new("");
    let guard = h.state.inflight.enter(
        "/v1/messages",
        "m",
        None,
        None,
        pill_router_core::ErrorCaller::NONE,
    );
    assert_eq!(h.state.inflight.count(), 1);
    assert!(
        !h.state
            .inflight
            .drain(std::time::Duration::from_millis(50))
            .await
    );
    let state = h.state.clone();
    let waiter = tokio::spawn(async move {
        state
            .inflight
            .drain(std::time::Duration::from_secs(5))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    drop(guard);
    assert!(waiter.await.unwrap());
}
