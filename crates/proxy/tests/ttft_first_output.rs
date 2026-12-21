//! A target's latency (the router's lowest-latency EWMA and the API pool's
//! ttft) is its time to first real output, not to its first keepalive.
//! Claude 5.x sends an empty `thinking_delta` about once a second while it
//! thinks: the reply commits on the first one (it is progress), but the
//! latency sample waits for the first text, thinking text, tool call,
//! image or other real output. A reply that never has any records no
//! sample. (Passthrough, translated stream, translated drain and harness
//! paths alike.)

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const MODEL: &str = "claude-opus-5-6";
/// The API provider's router target key and pool id.
const TARGET: &str = "api:a";
const PROVIDER: &str = "a";
/// Silent thinking before the first text: 3 keepalive beats of 100 ms.
const BEATS: usize = 3;
const BEAT: Duration = Duration::from_millis(100);
const THINK_MS: f64 = 300.0;
/// A marker only the upstream's own bytes carry: a passthrough reply
/// forwards it, a translated one never does.
const VERBATIM: &str = r#""marker":"verbatim""#;

#[derive(Clone, Copy, PartialEq)]
enum Ending {
    /// Thinks silently, then answers `ok`.
    Text,
    /// Thinks silently, then stops with no output at all.
    Stop,
    /// Thinks silently, then the body ends with no stop (truncated).
    Cut,
    /// Answers `ok` at once: no keepalive, no wait.
    TextFirst,
}

fn ev(v: Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
}

/// A Claude 5.6 reply: one keepalive at once (the commit), more every
/// [`BEAT`], then the [`Ending`].
fn reply(ending: Ending) -> Response {
    let start = format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",{VERBATIM},\"message\":{{\"id\":\"msg_1\",\"model\":\"{MODEL}\",\"usage\":{{\"input_tokens\":3}}}}}}\n\n"
    );
    let mut frames: Vec<(Duration, String)> = vec![(Duration::ZERO, start)];
    let keepalive = || {
        ev(json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": ""}}))
    };
    let mut text_index = 0;
    if ending != Ending::TextFirst {
        text_index = 1;
        frames.push((
            Duration::ZERO,
            ev(json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}})),
        ));
        frames.push((Duration::ZERO, keepalive()));
        for _ in 0..BEATS {
            frames.push((BEAT, keepalive()));
        }
        frames.push((
            Duration::ZERO,
            ev(json!({"type": "content_block_stop", "index": 0})),
        ));
    }
    if matches!(ending, Ending::Text | Ending::TextFirst) {
        for v in [
            json!({"type": "content_block_start", "index": text_index,
                "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": text_index,
                "delta": {"type": "text_delta", "text": "ok"}}),
            json!({"type": "content_block_stop", "index": text_index}),
        ] {
            frames.push((Duration::ZERO, ev(v)));
        }
    }
    if ending != Ending::Cut {
        for v in [
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 9}}),
            json!({"type": "message_stop"}),
        ] {
            frames.push((Duration::ZERO, ev(v)));
        }
    }
    let stream = futures::stream::unfold(frames.into_iter(), |mut it| async move {
        let (wait, frame) = it.next()?;
        tokio::time::sleep(wait).await;
        Some((Ok::<Bytes, std::io::Error>(Bytes::from(frame)), it))
    });
    let mut r = Response::new(Body::from_stream(stream));
    r.headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    r
}

async fn setup(ending: Ending) -> Harness {
    let rec = Recorder::default();
    let app = Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| {
            let rec = rec.clone();
            async move {
                rec.record(&h, &b);
                reply(ending)
            }
        }),
    );
    let base = spawn(app).await;
    Harness::new(&format!(
        r#"
        [[api_providers]]
        id = "{PROVIDER}"
        dialect = "anthropic_messages"
        base_url = "{base}"
        timeout_secs = 5

        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        target = {{ kind = "api_provider_pool", providers = ["{PROVIDER}"] }}
        "#
    ))
}

#[derive(Clone, Copy, Debug)]
enum Client {
    /// Anthropic client, streaming: upstream bytes forwarded verbatim.
    Passthrough,
    /// Chat Completions client, streaming: re-encoded event by event.
    TranslatedStream,
    /// Chat Completions client, not streaming: drained whole first.
    TranslatedDrain,
}

async fn ask(h: &Harness, client: Client) -> String {
    let (path, body) = match client {
        Client::Passthrough => (
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 64, "stream": true,
                "messages": [{"role": "user", "content": "think"}]}),
        ),
        Client::TranslatedStream | Client::TranslatedDrain => (
            "/v1/chat/completions",
            json!({"model": MODEL,
                "stream": matches!(client, Client::TranslatedStream),
                "messages": [{"role": "user", "content": "think"}]}),
        ),
    };
    let (status, _, out) = h.post(path, body).await;
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(status, 200, "{client:?}: {text}");
    // The path under test is the one taken.
    assert_eq!(
        text.contains(VERBATIM),
        matches!(client, Client::Passthrough),
        "{client:?}: {text}"
    );
    if matches!(client, Client::TranslatedDrain) {
        assert!(!text.contains("data:"), "{client:?}: {text}");
    }
    text
}

const CLIENTS: [Client; 3] = [
    Client::Passthrough,
    Client::TranslatedStream,
    Client::TranslatedDrain,
];

/// The reply commits on its first keepalive (at once) but its latency is
/// the time to its text: at least the silent think, on every path.
#[tokio::test]
async fn latency_is_the_time_to_first_output_not_to_the_first_keepalive() {
    for client in CLIENTS {
        let h = setup(Ending::Text).await;
        let text = ask(&h, client).await;
        assert!(text.contains("ok"), "{client:?}: {text}");
        let router = h.router.latency(TARGET).expect("a latency sample");
        let pool = h.state.pool.ewma(PROVIDER).expect("a pool ttft");
        // First sample of each EWMA: the sample itself.
        assert!(router >= THINK_MS, "{client:?}: router latency {router}");
        assert!(pool >= THINK_MS, "{client:?}: pool ttft {pool}");
        assert!(
            (router - pool).abs() < 1e-6,
            "{client:?}: one first-output time, {router} vs {pool}"
        );
    }
}

/// Committed on keepalives, then a stop with no output (or a body cut
/// short): no latency sample, and earlier values stay as they were.
#[tokio::test]
async fn a_reply_with_no_output_records_no_latency() {
    for (client, ending) in [
        (Client::Passthrough, Ending::Stop),
        (Client::TranslatedStream, Ending::Stop),
        (Client::TranslatedDrain, Ending::Stop),
        (Client::Passthrough, Ending::Cut),
        (Client::TranslatedStream, Ending::Cut),
    ] {
        // Nothing earlier: still nothing.
        let h = setup(ending).await;
        ask(&h, client).await;
        assert_eq!(h.router.latency(TARGET), None, "{client:?}");
        assert_eq!(h.state.pool.ewma(PROVIDER), None, "{client:?}");
        // An earlier sample is kept as is. (A fresh router: a cut-short
        // reply locks its target for a while.)
        let h = setup(ending).await;
        h.router.record_latency(TARGET, 1234.0);
        h.state.pool.record_success(PROVIDER, MODEL, Some(1234.0));
        ask(&h, client).await;
        assert_eq!(h.router.latency(TARGET), Some(1234.0), "{client:?}");
        assert_eq!(h.state.pool.ewma(PROVIDER), Some(1234.0), "{client:?}");
    }
}

/// A reply whose first event is text records its latency at commit, once:
/// each EWMA moves by exactly one (fast) sample.
#[tokio::test]
async fn a_text_first_reply_records_one_sample_at_commit() {
    for client in CLIENTS {
        let h = setup(Ending::TextFirst).await;
        h.router.record_latency(TARGET, 10_000.0);
        h.state.pool.record_success(PROVIDER, MODEL, Some(10_000.0));
        let text = ask(&h, client).await;
        assert!(text.contains("ok"), "{client:?}: {text}");
        // One sample s under 4 s: 0.8 * 10000 + 0.2 * s, in [8000, 8800).
        // Two would be under 7200 (0.64 * 10000 + 0.36 * s).
        let router = h.router.latency(TARGET).unwrap();
        let pool = h.state.pool.ewma(PROVIDER).unwrap();
        assert!((8000.0..8800.0).contains(&router), "{client:?}: {router}");
        assert!((8000.0..8800.0).contains(&pool), "{client:?}: {pool}");
    }
}

// ------------------------------------------------------------ harness

const HARNESS_CONFIG: &str = r#"
    [[accounts]]
    id = "cx"
    provider = "codex"

    [[models]]
    model = "gpt-5.5"
    [[models.tiers]]
    target = { kind = "subscription_pool", provider = "codex", accounts = ["cx"] }
"#;

/// A harness session that reports it is working (keepalives) every
/// [`BEAT`], then (`text`) answers in two parts a [`BEAT`] apart, or stops
/// with no output at all.
struct ThinkingBackend {
    text: bool,
}

#[async_trait]
impl SubscriptionBackend for ThinkingBackend {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        let mut evs: Vec<(Duration, StreamEvent)> = vec![
            (
                Duration::ZERO,
                StreamEvent::MessageStart {
                    id: None,
                    model: None,
                },
            ),
            (Duration::ZERO, StreamEvent::Keepalive),
        ];
        for _ in 0..BEATS {
            evs.push((BEAT, StreamEvent::Keepalive));
        }
        if self.text {
            evs.push((Duration::ZERO, StreamEvent::TextDelta { text: "ok".into() }));
            evs.push((BEAT, StreamEvent::TextDelta { text: "!".into() }));
        }
        evs.push((
            Duration::ZERO,
            StreamEvent::Stop {
                reason: "end_turn".into(),
            },
        ));
        Ok(
            futures::stream::unfold(evs.into_iter(), |mut it| async move {
                let (wait, ev) = it.next()?;
                tokio::time::sleep(wait).await;
                Some((Ok(ev), it))
            })
            .boxed(),
        )
    }
}

fn harness(text: bool) -> Harness {
    Harness::with(
        HARNESS_CONFIG,
        HarnessOpts {
            backend: Some(Arc::new(ThinkingBackend { text })),
            ..Default::default()
        },
    )
}

async fn ask_harness(h: &Harness, stream: bool) -> String {
    let (status, _, out) = h
        .post(
            "/v1/chat/completions",
            json!({"model": "gpt-5.5", "stream": stream,
                "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    let text = String::from_utf8_lossy(&out).to_string();
    assert_eq!(status, 200, "stream={stream}: {text}");
    text
}

/// On paused time the sample is the think exactly (to a millisecond):
/// the first output, not the second a beat later, streamed or drained.
#[tokio::test(start_paused = true)]
async fn a_harness_reply_records_its_time_to_first_output() {
    for stream in [true, false] {
        let h = harness(true);
        let text = ask_harness(&h, stream).await;
        assert!(text.contains("ok"), "{text}");
        let ms = h.router.latency("acct:cx").expect("a latency sample");
        assert!(
            (THINK_MS..THINK_MS + 1.0).contains(&ms),
            "stream={stream}: {ms}"
        );
    }
}

/// A harness reply that only reports it is working, then stops: no
/// latency sample, and an earlier one is kept as is.
#[tokio::test(start_paused = true)]
async fn a_harness_reply_with_no_output_records_no_latency() {
    for stream in [true, false] {
        let h = harness(false);
        ask_harness(&h, stream).await;
        assert_eq!(h.router.latency("acct:cx"), None, "stream={stream}");
        h.router.record_latency("acct:cx", 1234.0);
        ask_harness(&h, stream).await;
        assert_eq!(h.router.latency("acct:cx"), Some(1234.0), "stream={stream}");
    }
}
