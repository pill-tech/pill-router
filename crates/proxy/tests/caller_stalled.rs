//! A harness reply cut short because its caller did not read it settles with
//! no verdict on the account, wherever in the reply that comes out.

mod common;

use async_trait::async_trait;
use common::*;
use futures::StreamExt;
use pill_router_core::AccountConfig;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError, StreamEvent,
    SubscriptionBackend,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

const MODEL: &str = "claude-opus-5-5";

/// Every account streams `head`, then is cut off.
struct Stalled {
    head: Vec<StreamEvent>,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for Stalled {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        let mut events = vec![StreamEvent::MessageStart {
            id: None,
            model: None,
        }];
        events.extend(self.head.clone());
        events.push(StreamEvent::Error {
            kind: ErrorKind::CallerStalled,
            message: "not read in time".into(),
        });
        Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

fn harness(head: Vec<StreamEvent>) -> (Harness, Arc<Mutex<Vec<String>>>) {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let h = Harness::with(
        r#"
        [[accounts]]
        id = "acct-1"
        provider = "claude_code"
        [[accounts]]
        id = "acct-2"
        provider = "claude_code"
        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "claude_code" }
        "#,
        HarnessOpts {
            backend: Some(Arc::new(Stalled {
                head,
                calls: calls.clone(),
            })),
            clock: None,
        },
    );
    (h, calls)
}

#[tokio::test]
async fn it_is_answered_without_a_verdict_or_a_failover() {
    let output = || {
        vec![StreamEvent::TextDelta {
            text: "half".into(),
        }]
    };
    for (head, stream, status) in [
        (output(), true, 200),
        (output(), false, 502),
        // Before any output nothing was sent yet, not even to a stream.
        (vec![], true, 502),
        (vec![], false, 502),
    ] {
        let case = format!("{head:?}, stream: {stream}");
        let (h, calls) = harness(head);
        let req = json!({"model": MODEL, "stream": stream,
            "messages": [{"role": "user", "content": "hi"}]});
        let (s, _, body) = h.post("/v1/chat/completions", req).await;
        let body = String::from_utf8_lossy(&body).into_owned();
        assert_eq!(s.as_u16(), status, "{case}: {body}");
        assert!(body.contains("not read in time"), "{case}: {body}");
        assert!(!body.contains("[DONE]"), "{case}: {body}");
        assert_eq!(*calls.lock().unwrap(), ["acct-1"], "{case}");
        assert!(h.db.recent_errors(10).unwrap().is_empty(), "{case}");
        let locks = h.router.locks();
        assert!(locks.get("acct:acct-1", h.router.now()).is_none(), "{case}");
        assert_eq!(locks.transient_streak("acct:acct-1"), 0, "{case}");
    }
}
