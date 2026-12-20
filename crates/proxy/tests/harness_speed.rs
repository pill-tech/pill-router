//! Speed on harness (ACP) routes: the requested canonical speed reaches
//! the subscription backend, which sets it through the harness session's
//! own speed option and reports the speed the session runs at. The reply
//! says that speed (`x-pill-router-speed`), with `speed_downgraded` when
//! the harness could not run the one asked for, exactly as on the HTTP
//! paths. A harness that turns its speed down before any output is
//! reported at the slower speed, and a Claude Code harness serving a client
//! on another wire is asked for standard where Anthropic fast mode is not
//! allowed. (codex-acp and claude-agent-acp sessions are set a speed; the
//! backends here stand in for one. The real wiring is
//! `crates/server/tests/acp_speed.rs`.)

mod common;

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use common::*;
use futures::StreamExt;
use parking_lot::Mutex;
use pill_router_core::AccountConfig;
use pill_router_proxy::speed::{HEADER_SPEED, SPEED_DOWNGRADED};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ExecContext, ExecError, StreamEvent, SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODEL: &str = "gpt-5.5";
const REASON: &str = "x-pill-router-route-switch-reason";

const CONFIG: &str = r#"
    [[accounts]]
    id = "cx"
    provider = "codex"

    [[models]]
    model = "gpt-5.5"
    [[models.tiers]]
    target = { kind = "subscription_pool", provider = "codex", accounts = ["cx"] }
"#;

/// A harness backend whose session speed option offers `offers` (standard
/// always): a requested speed it offers runs, any other runs at standard.
/// Records the speed each attempt was asked for.
struct SpeedBackend {
    offers: Vec<&'static str>,
    asked: Mutex<Vec<Option<&'static str>>>,
}

impl SpeedBackend {
    fn new(offers: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            offers: offers.to_vec(),
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl SubscriptionBackend for SpeedBackend {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.asked.lock().push(ctx.speed);
        if let Some(r) = ctx.speed {
            let used = if self.offers.contains(&r) {
                r
            } else {
                "standard"
            };
            ctx.speed_used.set(used);
        }
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::TextDelta { text: "ok".into() }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .boxed())
    }
}

fn harness(backend: Arc<SpeedBackend>) -> Harness {
    Harness::with(
        CONFIG,
        HarnessOpts {
            backend: Some(backend),
            ..Default::default()
        },
    )
}

fn chat(tier: Option<&str>) -> Value {
    let mut v = json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]});
    if let Some(t) = tier {
        v["service_tier"] = json!(t);
    }
    v
}

fn messages(speed: Option<&str>) -> Value {
    let mut v = json!({"model": MODEL, "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}]});
    if let Some(s) = speed {
        v["speed"] = json!(s);
    }
    v
}

fn header<'h>(h: &'h HeaderMap, name: &str) -> Option<&'h str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn a_requested_speed_reaches_the_harness_and_is_reported() {
    let b = SpeedBackend::new(&["fast", "ultrafast"]);
    let h = harness(b.clone());
    // Anthropic `speed`, and OpenAI `service_tier` (`priority` is fast).
    for (path, body, want) in [
        ("/v1/messages", messages(Some("fast")), "fast"),
        ("/v1/chat/completions", chat(Some("priority")), "fast"),
        ("/v1/chat/completions", chat(Some("ultrafast")), "ultrafast"),
    ] {
        let (st, hd, out) = h.post(path, body).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&out));
        assert_eq!(b.asked.lock().last().copied().flatten(), Some(want));
        assert_eq!(header(&hd, HEADER_SPEED), Some(want), "{path}");
        assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED), "{path}");
    }
}

#[tokio::test]
async fn a_speed_the_harness_cannot_run_is_standard_and_downgraded() {
    // No speed option at all (an older harness), and one offering only fast.
    for offers in [&[][..], &["fast"][..]] {
        let b = SpeedBackend::new(offers);
        let h = harness(b.clone());
        let ask = if offers.is_empty() {
            "fast"
        } else {
            "ultrafast"
        };
        let (st, hd, out) = h.post("/v1/chat/completions", chat(Some(ask))).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&out));
        assert_eq!(b.asked.lock().as_slice(), &[Some(ask)]);
        assert_eq!(header(&hd, HEADER_SPEED), Some("standard"), "{offers:?}");
        assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED), "{offers:?}");
    }
}

#[tokio::test]
async fn no_speed_requested_asks_the_harness_for_none() {
    let b = SpeedBackend::new(&["fast"]);
    let h = harness(b.clone());
    let (st, hd, _) = h.post("/v1/messages", messages(None)).await;
    assert_eq!(st, StatusCode::OK);
    // `auto` names no speed.
    let (st2, hd2, _) = h.post("/v1/chat/completions", chat(Some("auto"))).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(b.asked.lock().as_slice(), &[None, None]);
    for hd in [hd, hd2] {
        assert!(hd.get(HEADER_SPEED).is_none());
        assert_ne!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
    }
}

#[tokio::test]
async fn a_backend_that_reports_nothing_runs_at_standard() {
    // A backend that never fills the slot (no harness speed support).
    struct Silent;
    #[async_trait]
    impl SubscriptionBackend for Silent {
        async fn execute(
            &self,
            _account: &AccountConfig,
            _req: &CanonicalRequest,
            _ctx: &ExecContext,
        ) -> Result<CanonicalStream, ExecError> {
            Ok(futures::stream::iter(vec![
                Ok(StreamEvent::MessageStart {
                    id: None,
                    model: None,
                }),
                Ok(StreamEvent::TextDelta { text: "ok".into() }),
                Ok(StreamEvent::Stop {
                    reason: "end_turn".into(),
                }),
            ])
            .boxed())
        }
    }
    let h = Harness::with(
        CONFIG,
        HarnessOpts {
            backend: Some(Arc::new(Silent)),
            ..Default::default()
        },
    );
    let (st, hd, _) = h.post("/v1/messages", messages(Some("fast"))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(header(&hd, HEADER_SPEED), Some("standard"));
    assert_eq!(header(&hd, REASON), Some(SPEED_DOWNGRADED));
}

/// A backend that reports `fast`, then lowers the slot to standard while
/// its stream runs: before the first text (`early`), or after it.
struct TurnsDown {
    early: bool,
}

#[async_trait]
impl SubscriptionBackend for TurnsDown {
    async fn execute(
        &self,
        _account: &AccountConfig,
        _req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        ctx.speed_used.set("fast");
        let slot = ctx.speed_used.clone();
        let early = self.early;
        Ok(futures::stream::iter(vec![
            Ok(StreamEvent::MessageStart {
                id: None,
                model: None,
            }),
            Ok(StreamEvent::TextDelta { text: "ok".into() }),
            Ok(StreamEvent::TextDelta { text: "!".into() }),
            Ok(StreamEvent::Stop {
                reason: "end_turn".into(),
            }),
        ])
        .inspect(move |ev| {
            let turn = match ev {
                Ok(StreamEvent::MessageStart { .. }) => early,
                // Pulled only after the first text committed the reply.
                Ok(StreamEvent::TextDelta { text }) => !early && text == "!",
                _ => false,
            };
            if turn {
                slot.set("standard");
            }
        })
        .boxed())
    }
}

#[tokio::test]
async fn a_speed_turned_down_before_output_is_reported() {
    // Before the first text, streamed or not; after it, a streamed reply's
    // headers are out already, while a non-streamed one is still collected.
    for (early, stream, want, downgraded) in [
        (true, false, "standard", true),
        (true, true, "standard", true),
        (false, true, "fast", false),
        (false, false, "standard", true),
    ] {
        let h = Harness::with(
            CONFIG,
            HarnessOpts {
                backend: Some(Arc::new(TurnsDown { early })),
                ..Default::default()
            },
        );
        let mut body = chat(Some("priority"));
        body["stream"] = json!(stream);
        let (st, hd, out) = h.post("/v1/chat/completions", body).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&out));
        assert_eq!(
            header(&hd, HEADER_SPEED),
            Some(want),
            "early={early} stream={stream}"
        );
        assert_eq!(
            header(&hd, REASON) == Some(SPEED_DOWNGRADED),
            downgraded,
            "early={early} stream={stream}"
        );
    }
}

const CLAUDE_CONFIG: &str = r#"
    [[accounts]]
    id = "cc"
    provider = "claude_code"

    [[models]]
    model = "claude-opus-5-5"
    [[models.tiers]]
    target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }

    [[models]]
    model = "claude-plain"
    [[models.tiers]]
    target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }

    [[models]]
    model = "claude-listed"
    speeds = ["standard", "fast"]
    [[models.tiers]]
    target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc"] }
"#;

#[tokio::test]
async fn claude_code_harness_gets_fast_only_where_anthropic_fast_mode_is_allowed() {
    let b = SpeedBackend::new(&["fast"]);
    let h = Harness::with(
        CLAUDE_CONFIG,
        HarnessOpts {
            backend: Some(b.clone()),
            ..Default::default()
        },
    );
    let chat_on = |model: &str| {
        json!({"model": model, "service_tier": "priority",
            "messages": [{"role": "user", "content": "hi"}]})
    };
    let messages_on = |model: &str| {
        json!({"model": model, "max_tokens": 64, "speed": "fast",
            "messages": [{"role": "user", "content": "hi"}]})
    };
    for (path, body, asked, ran) in [
        // A fast mode model, or a route listing fast: fast.
        (
            "/v1/chat/completions",
            chat_on("claude-opus-5-5"),
            "fast",
            "fast",
        ),
        (
            "/v1/chat/completions",
            chat_on("claude-listed"),
            "fast",
            "fast",
        ),
        // Neither: a speed from another wire is asked as standard.
        (
            "/v1/chat/completions",
            chat_on("claude-plain"),
            "standard",
            "standard",
        ),
        // An Anthropic client's own `speed` goes as sent.
        ("/v1/messages", messages_on("claude-plain"), "fast", "fast"),
    ] {
        let (st, hd, out) = h.post(path, body.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&out));
        assert_eq!(
            b.asked.lock().last().copied().flatten(),
            Some(asked),
            "{body}"
        );
        assert_eq!(header(&hd, HEADER_SPEED), Some(ran), "{body}");
        assert_eq!(
            header(&hd, REASON) == Some(SPEED_DOWNGRADED),
            ran != "fast",
            "{body}"
        );
    }
}
