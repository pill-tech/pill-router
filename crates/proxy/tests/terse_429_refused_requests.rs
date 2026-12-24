//! Anthropic refuses a Claude Code account's HTTP OAuth with a terse 429, and
//! the harness path then finds the request itself at fault: that says nothing
//! about the account, which is neither locked nor charged a strike.

mod common;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use chrono::Duration;
use common::*;
use futures::StreamExt;
use pill_router_core::modality::PromptCaps;
use pill_router_core::routing::{
    AffinityDecision, LockKind, QuotaLock, SessionKey, SessionKeySource,
};
use pill_router_core::{AccountConfig, ManualClock, OAuthCredential, SubscriptionProvider};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ErrorKind, ExecContext, ExecError, StreamEvent,
    SubscriptionBackend,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const MODEL: &str = "claude-haiku-5-5";
const ACCOUNTS: [&str; 2] = ["cc", "cc2"];

/// What is wrong with the request, or with its caller.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// An image `data:` URL that is not base64.
    ImageUrl,
    /// A document behind a URL that answers 404.
    Fetch,
    /// A document over the inline cap once fetched.
    TooLarge,
    /// The harness's prompt cannot be built from it.
    Prompt,
    /// The caller stopped reading before any output.
    Stalled,
    /// Nothing, but `cc`'s harness takes no PDF: it is never asked.
    NoPdf,
}

const REFUSED: [Fault; 4] = [
    Fault::ImageUrl,
    Fault::Fetch,
    Fault::TooLarge,
    Fault::Prompt,
];

impl Fault {
    fn request(self, files: &str) -> Value {
        let part = match self {
            Fault::ImageUrl => {
                json!({"type": "image", "source": {"type": "url", "url": "data:image/png,plain"}})
            }
            Fault::Fetch => {
                json!({"type": "document", "source": {"type": "url", "url": format!("{files}/missing.pdf")}})
            }
            Fault::TooLarge => {
                json!({"type": "document", "source": {"type": "url", "url": format!("{files}/big.pdf")}})
            }
            Fault::Prompt | Fault::Stalled => json!({"type": "text", "text": "hi"}),
            Fault::NoPdf => {
                json!({"type": "document", "source": {"type": "base64",
                    "media_type": "application/pdf", "data": "JVBERi0xLjQ="}})
            }
        };
        json!({"model": MODEL, "max_tokens": 16, "messages": [
            {"role": "user", "content": [part, {"type": "text", "text": "go on"}]}
        ]})
    }

    /// The harness path's own answer.
    fn answer(self) -> (u16, &'static str) {
        match self {
            Fault::ImageUrl => (400, "image data URL is not base64"),
            Fault::Fetch => (400, "media prefetch failed"),
            Fault::TooLarge => (413, "inline media"),
            Fault::Prompt => (400, "no such prompt"),
            Fault::Stalled => (502, "not read in time"),
            Fault::NoPdf => unreachable!("no harness is asked"),
        }
    }
}

struct Backend {
    fault: Fault,
    /// `cc2`'s harness takes the request and hits a limit.
    limited: bool,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl SubscriptionBackend for Backend {
    async fn execute(
        &self,
        account: &AccountConfig,
        _req: &CanonicalRequest,
        _ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.calls.lock().unwrap().push(account.id.clone());
        assert!(
            matches!(self.fault, Fault::Prompt | Fault::Stalled),
            "refused before the harness: {:?}",
            self.fault
        );
        if self.limited && account.id == "cc2" {
            return Err(ExecError::RateLimited { retry_at: None });
        }
        if self.fault == Fault::Prompt {
            return Err(ExecError::Client("no such prompt".into()));
        }
        let events = [
            StreamEvent::MessageStart {
                id: None,
                model: None,
            },
            StreamEvent::Error {
                kind: ErrorKind::CallerStalled,
                message: "not read in time".into(),
            },
        ];
        Ok(futures::stream::iter(events.map(Ok)).boxed())
    }
}

/// How `cc2`, the second account, is reached. A Claude account unless named
/// otherwise; another provider's has a tier of its own, behind `cc`'s.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Second {
    None,
    HttpOauth,
    HarnessOnly,
    AntigravityHarness,
    CodexHttpOauth,
}

/// When the request meets `cc2`, and whether it is locked then.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meets {
    /// After `cc`.
    After,
    /// After `cc`, but locked: the plan passes it over.
    AfterLocked,
    /// Before `cc`: the session is bound to it.
    Before,
    /// Before `cc`, but locked: waited on, and still locked after that.
    BeforeLocked,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    None,
    Serves,
    Fails,
    /// Passed over by the plan.
    Locked,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    fault: Fault,
    /// The memo sends the request to the harness first.
    memo: bool,
    second: Second,
    meets: Meets,
    /// `cc2`'s harness hits a limit.
    limited: bool,
    api: Api,
}

struct Ran {
    h: Harness,
    /// The accounts' locks before the request.
    locks: [Option<QuotaLock>; 2],
    status: u16,
    body: String,
    /// HTTP OAuth calls, harness calls, document fetches, API calls.
    oauth: usize,
    harness: Vec<String>,
    fetches: usize,
    api: usize,
}

async fn files() -> (String, Arc<AtomicUsize>) {
    let gets = Arc::new(AtomicUsize::new(0));
    let (missing, big) = (gets.clone(), gets.clone());
    let app = Router::new()
        .route(
            "/missing.pdf",
            get(move || async move {
                missing.fetch_add(1, Ordering::SeqCst);
                axum::http::StatusCode::NOT_FOUND
            }),
        )
        .route(
            "/big.pdf",
            get(move || async move {
                big.fetch_add(1, Ordering::SeqCst);
                let mut body = b"%PDF-1.4".to_vec();
                body.resize(4000, b'x');
                ([("content-type", "application/pdf")], body)
            }),
        );
    (spawn(app).await, gets)
}

/// A mock Anthropic `/v1/messages` that answers every call alike.
async fn anthropic(status: u16, reply: Value) -> (String, Recorder) {
    let rec = Recorder::default();
    let seen = rec.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, b: Bytes| async move {
            seen.record(&h, &b);
            json_resp(status, reply)
        }),
    );
    (spawn(app).await, rec)
}

/// How long `cc2` is locked when it is waited on, and how long a request may
/// wait: not twice.
const LOCK_MS: i64 = 200;
const WAIT_MS: i64 = 300;
const SESSION: &str = "bound-to-cc2";

async fn run(case: Case) -> Ran {
    let terse = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Error"}});
    let (oauth_url, oauth) = anthropic(429, terse).await;
    let (api_url, api) = if case.api == Api::Fails {
        let busy =
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}});
        anthropic(503, busy).await
    } else {
        let reply = json!({"id": "msg_api", "type": "message", "role": "assistant",
            "model": MODEL, "content": [{"type": "text", "text": "via api"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 2}});
        anthropic(200, reply).await
    };
    let (files, gets) = files().await;
    let pdf = r#"{ "claude-*" = ["text", "image", "pdf"] }"#;
    let mut toml = format!(
        r#"
        [server]
        max_body_bytes = 4096
        [affinity]
        short_lock_wait_ms = {WAIT_MS}
        [pollers]
        anthropic_base_url = "{oauth_url}"
        [subscriptions.claude_code]
        input_modalities = {pdf}
        acp_input_modalities = {{ "*" = ["image", "pdf"] }}
        [[accounts]]
        id = "cc"
        provider = "claude_code"
        http_oauth_enabled = true
        "#
    );
    let provider = match case.second {
        Second::AntigravityHarness => SubscriptionProvider::Antigravity,
        Second::CodexHttpOauth => SubscriptionProvider::Codex,
        _ => SubscriptionProvider::ClaudeCode,
    };
    if case.second != Second::None {
        let http = matches!(case.second, Second::HttpOauth | Second::CodexHttpOauth);
        toml.push_str(&format!(
            r#"
        [[accounts]]
        id = "cc2"
        provider = "{provider}"
        http_oauth_enabled = {http}
        "#
        ));
    }
    let mut second_tier = String::new();
    if provider != SubscriptionProvider::ClaudeCode {
        second_tier = format!(
            r#"
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "{provider}" }}
        "#
        );
    }
    let mut api_tier = "";
    if case.api != Api::None {
        toml.push_str(&format!(
            r#"
        [[api_providers]]
        id = "an"
        dialect = "anthropic_messages"
        base_url = "{api_url}"
        input_modalities = {pdf}
        "#
        ));
        api_tier = r#"
        [[models.tiers]]
        target = { kind = "api_provider_pool", providers = ["an"] }
        "#;
    }
    toml.push_str(&format!(
        r#"
        [[models]]
        model = "{MODEL}"
        [[models.tiers]]
        strategy = "strict_priority"
        target = {{ kind = "subscription_pool", provider = "claude_code" }}
        {second_tier}
        {api_tier}"#
    ));
    let harness: Arc<Mutex<Vec<String>>> = Arc::default();
    let backend = Backend {
        fault: case.fault,
        limited: case.limited,
        calls: harness.clone(),
    };
    // A clock that stands still: a lock that is waited on outlasts the wait.
    let clock = ManualClock::new(chrono::Utc::now());
    let h = Harness::with(
        &toml,
        HarnessOpts {
            backend: Some(Arc::new(backend)),
            clock: Some(Arc::new(clock)),
        },
    );
    for (id, provider) in [("cc", SubscriptionProvider::ClaudeCode), ("cc2", provider)] {
        h.db.upsert_account(id, provider, "", "active").unwrap();
        let cred = OAuthCredential {
            access_token: format!("at-{id}").into(),
            ..Default::default()
        };
        h.db.set_account_credential(&h.vault, id, &cred.to_secret(), None)
            .unwrap();
        h.router.prompt_caps().set(
            id,
            PromptCaps {
                image: true,
                audio: false,
                embedded_context: case.fault != Fault::NoPdf || id == "cc2",
            },
        );
    }
    let now = h.router.now();
    if case.memo {
        h.state.terse_oauth_memo.record("cc", MODEL, now);
    }
    if case.api == Api::Locked {
        h.router.locks().observe_rejection(
            "api:an",
            LockKind::Transient,
            now,
            now + Duration::minutes(10),
            "overloaded",
        );
    }
    let locked_for = match case.meets {
        Meets::AfterLocked => Some(Duration::minutes(10)),
        Meets::BeforeLocked => Some(Duration::milliseconds(LOCK_MS)),
        Meets::After | Meets::Before => None,
    };
    if let Some(lock) = locked_for {
        let kind = LockKind::Transient;
        let locks = h.router.locks();
        locks.observe_rejection("acct:cc2", kind, now, now + lock, "busy");
    }
    let mut headers = Vec::new();
    if matches!(case.meets, Meets::Before | Meets::BeforeLocked) {
        let session = SessionKey {
            value: SESSION.into(),
            source: SessionKeySource::Header,
            field: "x-claude-code-session-id".into(),
        };
        h.router.bind(MODEL, &session, "acct:cc2");
        headers.push(("x-claude-code-session-id", SESSION));
        let cfg = h.state.config.current();
        let plan = h.router.plan_readonly(&cfg, MODEL, Some(&session)).unwrap();
        let waits = matches!(plan.affinity, AffinityDecision::WaitThenUse { .. });
        assert_eq!(waits, case.meets == Meets::BeforeLocked, "{case:?}");
    }
    let locks = ACCOUNTS.map(|id| h.router.locks().get(&format!("acct:{id}"), now));
    let started = std::time::Instant::now();
    let (status, _, body) = h
        .post_with("/v1/messages", case.fault.request(&files), &headers)
        .await;
    if case.meets == Meets::BeforeLocked {
        let waited = started.elapsed().as_millis();
        assert!(waited >= LOCK_MS as u128, "{case:?}: {waited} ms");
    }
    let harness = harness.lock().unwrap().clone();
    Ran {
        status: status.as_u16(),
        body: String::from_utf8_lossy(&body).into_owned(),
        oauth: oauth.count(),
        harness,
        fetches: gets.load(Ordering::SeqCst),
        api: api.count(),
        locks,
        h,
    }
}

impl Ran {
    fn rows(&self, kind: &str) -> usize {
        let rows = self.h.db.recent_errors(100).unwrap();
        rows.iter().filter(|e| e.kind == kind).count()
    }

    fn assert_accounts_untouched(&self, case: Case) {
        for (id, before) in ACCOUNTS.iter().zip(&self.locks) {
            let key = format!("acct:{id}");
            let locks = self.h.router.locks();
            let lock = locks.get(&key, self.h.router.now());
            assert_eq!(&lock, before, "{case:?}: {key}");
            assert_eq!(locks.transient_streak(&key), 0, "{case:?}: {key}");
        }
        let rows = self.h.db.recent_errors(100).unwrap();
        let blamed = rows.iter().find(|e| {
            e.kind == "transient" && e.target.as_ref().is_some_and(|t| t.starts_with("acct:"))
        });
        assert!(blamed.is_none(), "{case:?}: {blamed:?}");
    }
}

fn cases(faults: &[Fault], apis: &[Api]) -> Vec<Case> {
    let mut all = Vec::new();
    for &fault in faults {
        for memo in [false, true] {
            for second in [Second::None, Second::HttpOauth, Second::HarnessOnly] {
                for &api in apis {
                    all.push(Case {
                        fault,
                        memo,
                        second,
                        meets: Meets::After,
                        limited: false,
                        api,
                    });
                }
            }
        }
    }
    all
}

#[tokio::test]
async fn a_request_the_harness_refuses_locks_no_account() {
    for case in cases(&REFUSED, &[Api::None, Api::Serves]) {
        let ran = run(case).await;
        let (status, says) = case.fault.answer();
        if case.api == Api::Serves {
            assert_eq!(ran.status, 200, "{case:?}: {}", ran.body);
            assert!(ran.body.contains("via api"), "{case:?}: {}", ran.body);
        } else {
            assert_eq!(ran.status, status, "{case:?}: {}", ran.body);
            assert!(ran.body.contains(says), "{case:?}: {}", ran.body);
        }
        assert_eq!(ran.api, usize::from(case.api == Api::Serves), "{case:?}");
        ran.assert_accounts_untouched(case);
        // One refusal over HTTP OAuth: no other such account is asked, and no
        // account's harness twice.
        assert_eq!(ran.oauth, 1, "{case:?}");
        assert_eq!(ran.rows("oauth_terse_429_unfallbackable"), 1, "{case:?}");
        assert_eq!(ran.rows("oauth_terse_429_fallback"), 0, "{case:?}");
        assert!(
            !ran.h
                .state
                .terse_oauth_memo
                .is_active("cc", MODEL, ran.h.router.now())
        );
        let harnesses = match case.second {
            Second::HarnessOnly => 2,
            _ => 1,
        };
        match case.fault {
            Fault::Prompt => assert_eq!(ran.harness, ACCOUNTS[..harnesses], "{case:?}"),
            _ => assert!(ran.harness.is_empty(), "{case:?}"),
        }
        if matches!(case.fault, Fault::Fetch | Fault::TooLarge) {
            assert!((1..=harnesses).contains(&ran.fetches), "{case:?}");
        }
    }
}

/// An API provider that may serve a retry keeps the answer retryable.
#[tokio::test]
async fn a_refused_request_is_a_503_while_an_api_provider_is_out() {
    for case in cases(&REFUSED, &[Api::Fails, Api::Locked]) {
        let ran = run(case).await;
        assert_eq!(ran.status, 503, "{case:?}: {}", ran.body);
        assert_eq!(ran.api > 0, case.api == Api::Fails, "{case:?}");
        ran.assert_accounts_untouched(case);
    }
}

/// A caller that stopped reading is answered at once: no other target.
#[tokio::test]
async fn a_stalled_caller_is_answered_as_it_is() {
    for case in cases(&[Fault::Stalled], &[Api::None, Api::Serves]) {
        let ran = run(case).await;
        let (status, says) = case.fault.answer();
        assert_eq!(ran.status, status, "{case:?}: {}", ran.body);
        assert!(ran.body.contains(says), "{case:?}: {}", ran.body);
        assert_eq!(ran.harness, ["cc"], "{case:?}");
        assert_eq!(ran.oauth, usize::from(!case.memo), "{case:?}");
        assert_eq!(ran.api, 0, "{case:?}");
        ran.assert_accounts_untouched(case);
    }
}

/// The [`cases`] of `faults` with `cc2` reached and met as given.
fn cases_with(faults: &[Fault], second: Second, meets: Meets, api: Api) -> Vec<Case> {
    let mut all = cases(faults, &[api]);
    all.retain(|c| c.second == Second::None);
    for c in &mut all {
        (c.second, c.meets) = (second, meets);
    }
    all
}

/// Another account that only its harness serves is locked for now, and is
/// never asked: it would refuse the request alike, so a retry gains nothing.
/// The order does not matter.
#[tokio::test]
async fn a_locked_harness_only_account_does_not_hide_the_refusal() {
    for meets in [Meets::AfterLocked, Meets::BeforeLocked] {
        let mut all = cases_with(&REFUSED, Second::HarnessOnly, meets, Api::None);
        let other = Second::AntigravityHarness;
        all.extend(cases_with(&[Fault::Prompt], other, meets, Api::None));
        for case in all {
            let ran = run(case).await;
            let (status, says) = case.fault.answer();
            assert_eq!(ran.status, status, "{case:?}: {}", ran.body);
            assert!(ran.body.contains(says), "{case:?}: {}", ran.body);
            assert!(!ran.harness.iter().any(|id| id == "cc2"), "{case:?}");
            assert_eq!(ran.oauth, 1, "{case:?}");
            ran.assert_accounts_untouched(case);
        }
    }
}

/// An account that HTTP OAuth reaches, or an API provider, may still take
/// what a harness refused: while it is out, the answer stays retryable.
#[tokio::test]
async fn a_refused_request_is_a_503_while_another_way_in_is_locked() {
    for meets in [Meets::AfterLocked, Meets::BeforeLocked] {
        let prompt = [Fault::Prompt];
        let mut all = cases_with(&prompt, Second::CodexHttpOauth, meets, Api::None);
        all.extend(cases_with(&prompt, Second::HarnessOnly, meets, Api::Fails));
        for case in all {
            let ran = run(case).await;
            assert_eq!(ran.status, 503, "{case:?}: {}", ran.body);
            assert_eq!(ran.harness, ["cc"], "{case:?}");
            ran.assert_accounts_untouched(case);
        }
    }
}

/// A harness that was asked and hit a limit had taken the request: a retry
/// may be served, whatever `cc`'s harness said.
#[tokio::test]
async fn a_refused_request_is_a_503_after_another_harness_hit_a_limit() {
    for meets in [Meets::After, Meets::Before] {
        for mut case in cases_with(&[Fault::Prompt], Second::HarnessOnly, meets, Api::None) {
            case.limited = true;
            let ran = run(case).await;
            assert_eq!(ran.status, 503, "{case:?}: {}", ran.body);
            let mut asked = ACCOUNTS;
            if meets == Meets::Before {
                asked.reverse();
            }
            assert_eq!(ran.harness, asked, "{case:?}");
        }
    }
}

/// No harness refused the request, `cc`'s cannot take it: the locked account
/// that only its harness serves may, once its lock ends.
#[tokio::test]
async fn a_locked_harness_only_account_is_a_503_without_a_refusal() {
    let (second, meets) = (Second::HarnessOnly, Meets::BeforeLocked);
    for case in cases_with(&[Fault::NoPdf], second, meets, Api::None) {
        let ran = run(case).await;
        assert_eq!(ran.status, 503, "{case:?}: {}", ran.body);
        assert_eq!(ran.oauth, 1, "{case:?}");
        assert!(ran.harness.is_empty(), "{case:?}");
        assert_eq!(ran.rows("oauth_terse_429_unfallbackable"), 1, "{case:?}");
        ran.assert_accounts_untouched(case);
    }
}
