//! A Grok account connected to xAI directly beside an API provider, and with
//! remote images. Everything else of the direct connection is tested through
//! the whole server (`crates/server/tests/grok_direct.rs`).

mod common;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use common::*;
use pill_router_core::SubscriptionProvider;
use pill_router_core::credentials::OAuthCredential;
use pill_router_core::routing::account_key;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A streamed reply: a reasoning item with `sealed`, in words too if asked for
/// `tools`, then a message, or a call of the tool.
fn reply(sealed: &str, tools: bool) -> Response {
    let mut output = json!([
        {"id": "rs", "type": "reasoning", "summary": [], "encrypted_content": sealed},
        {"id": "m", "type": "message", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "pong", "annotations": []}]}]);
    if tools {
        output[0]["summary"] = json!([{"type": "summary_text", "text": THOUGHT}]);
        output[1] = json!({"id": "f", "type": "function_call", "call_id": "call_1",
            "name": "look", "arguments": "{}", "status": "completed"});
    }
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": "r", "model": "grok-9", "status": "in_progress"}})];
    for (i, item) in output.as_array().unwrap().iter().enumerate() {
        if item["type"] == "function_call" {
            events.push(
                json!({"type": "response.output_item.added", "output_index": i, "item": item}),
            );
            events.push(json!({"type": "response.function_call_arguments.delta",
                "output_index": i, "item_id": "f", "delta": item["arguments"]}));
        }
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(
        json!({"type": "response.completed", "response": {"id": "r", "model": "grok-9",
        "object": "response", "status": "completed", "output": output,
        "usage": {"input_tokens": 9, "output_tokens": 3}}}),
    );
    sse(events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect::<String>())
}

const THOUGHT: &str = "I think so";

struct Setup {
    h: Harness,
    plan: Recorder,
    api: Recorder,
    /// The plan endpoint answers 500.
    down: Arc<AtomicBool>,
}

/// `grok-9` on a Grok plan connected directly, then on a provider that speaks
/// `dialect`.
async fn setup(dialect: &str) -> Setup {
    let (plan, api, down) = (
        Recorder::default(),
        Recorder::default(),
        Arc::new(AtomicBool::new(false)),
    );
    let serve = |rec: &Recorder, sealed: &'static str, down: Arc<AtomicBool>| {
        let rec = rec.clone();
        spawn(Router::new().route(
            "/v1/responses",
            post(move |h: HeaderMap, b: Bytes| {
                let (rec, down) = (rec.clone(), down.clone());
                async move {
                    rec.record(&h, &b);
                    let tools = rec.last_body().get("tools").is_some();
                    match down.load(Ordering::SeqCst) {
                        true => json_resp(500, json!({"error": "broken"})),
                        false => reply(sealed, tools),
                    }
                }
            }),
        ))
    };
    let xai = serve(&plan, "sealed-for-the-plan", down.clone()).await;
    let (other, path) = match dialect {
        "anthropic_messages" => {
            let rec = api.clone();
            let answer = post(move |h: HeaderMap, b: Bytes| async move {
                rec.record(&h, &b);
                sse(anthropic_text_sse("pong"))
            });
            (spawn(Router::new().route("/v1/messages", answer)).await, "")
        }
        _ => {
            let sealed = "sealed-for-the-api";
            (serve(&api, sealed, Arc::default()).await, "/v1")
        }
    };
    let h = Harness::new(&format!(
        r#"
        [pollers]
        grok_base_url = "{xai}"
        [[accounts]]
        id = "g1"
        provider = "grok"
        http_oauth_enabled = true
        [[api_providers]]
        id = "api"
        dialect = "{dialect}"
        base_url = "{other}{path}"
        [[models]]
        model = "grok-9"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "grok", accounts = ["g1"] }}
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["api"] }}
        "#
    ));
    h.add_key("api", "sk-made-up-0123456789");
    h.db.upsert_account("g1", SubscriptionProvider::Grok, "g1", "active")
        .unwrap();
    let file = json!({"https://auth.x.ai::c": {"key": "g1-access", "auth_mode": "oidc",
        "refresh_token": "g1-refresh"}});
    let cred = OAuthCredential {
        access_token: file.to_string().into(),
        ..Default::default()
    };
    h.db.set_account_credential(&h.vault, "g1", &cred.to_secret(), None)
        .unwrap();
    Setup { h, plan, api, down }
}

fn sealed_in(body: &Value) -> Vec<&str> {
    let items = body["input"].as_array().unwrap();
    items
        .iter()
        .filter_map(|i| i["encrypted_content"].as_str())
        .collect()
}

/// What a plan account sealed goes back to it alone: not to an xAI API
/// provider the next turn fails over to, which still gets its own.
#[tokio::test]
async fn a_plans_sealed_reasoning_never_reaches_an_api_provider() {
    let s = setup("openai_responses").await;
    let turn = |input: Value| json!({"model": "grok-9", "input": input});
    let user = json!({"type": "message", "role": "user", "content": "ping"});
    let (status, _, text) = s.h.post("/v1/responses", turn(json!([user]))).await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    let first: Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(s.api.count(), 0);

    s.down.store(true, Ordering::SeqCst);
    let mut input = vec![user.clone()];
    input.extend(first["output"].as_array().unwrap().iter().cloned());
    input.push(user.clone());
    let (status, _, text) = s.h.post("/v1/responses", turn(json!(input))).await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    // The plan is asked first, with its own; the provider gets the turn
    // without it, and all the rest.
    assert_eq!(sealed_in(&s.plan.last_body()), ["sealed-for-the-plan"]);
    let got = s.api.last_body();
    assert!(!got.to_string().contains("sealed-for-the-plan"), "{got}");
    assert!(got.to_string().contains("pong"), "{got}");

    let second: Value = serde_json::from_slice(&text).unwrap();
    input.extend(second["output"].as_array().unwrap().iter().cloned());
    input.push(user);
    let (status, _, text) = s.h.post("/v1/responses", turn(json!(input))).await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    assert_eq!(sealed_in(&s.api.last_body()), ["sealed-for-the-api"]);

    // Nor does the plan get what the provider sealed.
    s.down.store(false, Ordering::SeqCst);
    s.h.router.locks().clear(&account_key("g1"));
    let (status, _, text) = s.h.post("/v1/responses", turn(json!(input))).await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    assert_eq!(sealed_in(&s.plan.last_body()), ["sealed-for-the-plan"]);

    // Nor does a provider of the Anthropic format, to which a stored signature
    // would be put back, whoever sent the block and in whatever form.
    let s = setup("anthropic_messages").await;
    let tools = json!([{"name": "look", "input_schema": {"type": "object"}}]);
    let thinking = json!({"type": "enabled", "budget_tokens": 1024});
    let turn = |messages: &[Value]| {
        json!({"model": "grok-9", "max_tokens": 4096, "messages": messages,
            "tools": tools, "thinking": thinking})
    };
    let user = json!({"role": "user", "content": "ping"});
    let (status, _, text) =
        s.h.post("/v1/messages", turn(std::slice::from_ref(&user)))
            .await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    let first: Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(s.api.count(), 0);
    let blocks = first["content"].as_array().unwrap();
    assert_eq!(blocks[0]["thinking"], THOUGHT, "{first}");
    let call = blocks.last().unwrap();
    assert_eq!(call["type"], "tool_use", "{first}");

    s.down.store(true, Ordering::SeqCst);
    let sealed = "sealed-for-the-plan";
    let result = json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": call["id"], "content": "seen"}]});
    for block in [
        blocks[0].clone(),
        json!({"type": "thinking", "thinking": THOUGHT, "signature": sealed}),
        json!({"type": "thinking", "thinking": "other words", "signature": sealed}),
        json!({"type": "redacted_thinking", "data": sealed}),
    ] {
        let said = json!({"role": "assistant", "content": [block, call]});
        let messages = [user.clone(), said, result.clone()];
        let asked = s.api.count();
        let (status, _, text) = s.h.post("/v1/messages", turn(&messages)).await;
        assert_eq!(status, StatusCode::OK, "{block}: {text:?}");
        assert_eq!(s.api.count(), asked + 1, "{block}");
        let got = s.api.last_body();
        assert!(!got.to_string().contains(sealed), "{block}: {got}");
        // A turn that calls a tool and lost its thinking cannot go on
        // thinking: the rest of it goes, without.
        let said = got["messages"][1]["content"].as_array().unwrap();
        assert_eq!(said.len(), 1, "{block}: {got}");
        assert_eq!(said[0]["type"], "tool_use", "{block}: {got}");
        assert!(got.get("thinking").is_none(), "{block}: {got}");
        // Without a tool call it may.
        let said = json!({"role": "assistant", "content": [block,
            {"type": "text", "text": "pong"}]});
        let messages = [user.clone(), said, user.clone()];
        let (status, _, text) = s.h.post("/v1/messages", turn(&messages)).await;
        assert_eq!(status, StatusCode::OK, "{block}: {text:?}");
        let got = s.api.last_body();
        assert!(!got.to_string().contains(sealed), "{block}: {got}");
        assert_eq!(got["thinking"], thinking, "{block}: {got}");
        s.h.router.locks().clear(&account_key("g1"));
    }
}

/// The router fetches a remote image itself: xAI gets the image, never the
/// client's link.
#[tokio::test]
async fn a_remote_image_is_fetched_and_sent_inline() {
    let files = spawn(
        Router::new()
            .route(
                "/a.png",
                get(|| async {
                    (
                        [("content-type", "image/png")],
                        b"\x89PNG\r\n\x1a\n".to_vec(),
                    )
                }),
            )
            .route("/page", get(|| async { "<html>" })),
    )
    .await;
    let s = setup("openai_responses").await;
    let with = |path: &str| {
        json!({"model": "grok-9", "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": format!("{files}{path}?sig=mine")}]}]})
    };
    let (status, _, text) = s.h.post("/v1/responses", with("/a.png")).await;
    assert_eq!(status, StatusCode::OK, "{text:?}");
    let got = s.plan.last_body();
    assert!(!got.to_string().contains("sig=mine"), "{got}");
    let part = &got["input"][0]["content"][0];
    assert_eq!(part["type"], "input_image", "{got}");
    assert_eq!(part["detail"], "auto", "{got}");
    assert_eq!(part["image_url"], "data:image/png;base64,iVBORw0KGgo=");

    // What is no image is the client's error.
    let (status, _, text) = s.h.post("/v1/responses", with("/page")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text:?}");
    assert_eq!((s.plan.count(), s.api.count()), (1, 0));
    let now = s.h.router.now();
    assert!(s.h.router.locks().get(&account_key("g1"), now).is_none());
}
