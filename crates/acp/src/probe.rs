//! Isolated validation probe: one tiny ACP turn on exactly one account.
//!
//! [`probe_account`] asks one account's harness for a one-word reply in a
//! throwaway harness session, outside the routing pool, and reports what
//! happened as a [`ProbeResult`]. It answers "can this account serve a turn
//! right now?" without disturbing anything the router relies on:
//!
//! - one session, one turn, closed afterwards however the probe ends
//!   (success, error, timeout, or the caller dropping the future);
//! - it only talks to the [`HarnessManager`]: it never touches the model
//!   pool, grants, session affinity, quota locks, usage records or demand,
//!   so a failed probe locks nothing and a passing one counts as no usage;
//! - it never reads the account's `enabled` flag, so it works on a disabled
//!   account too (the caller decides whether to allow that);
//! - like a headless routed session, it runs in a fresh scratch directory
//!   outside the data directory, picks the harness's read-only mode when
//!   one is advertised, and refuses every agent->client request (permission
//!   prompts are cancelled, file access is denied), so it can never hang on
//!   a question nobody answers.
//!
//! A turn fails when `session/new`, the model selection or `session/prompt`
//! returns an error, or when the harness reports a limit or asks for
//! account verification inside the turn (an error frame or Antigravity's
//! quota or verification banner), even if the prompt itself then ends
//! normally. The reply text is not checked. Error text is classified and
//! scrubbed by [`ProbeResult::failed`]; the verification banner (which
//! carries a one-time sign-in link) is never used as text, only
//! [`HARNESS_VALIDATION_SUMMARY`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::future::BoxFuture;
use pill_router_core::AccountConfig;
use pill_router_core::SubscriptionProvider;
use pill_router_core::account_health::{ProbeErrorClass, ProbeResult};
use serde_json::{Value, json};

use crate::error::AcpError;
use crate::harness::{AcpChild, ChildEvent, ChildSessionGuard, HarnessManager};
use crate::protocol::{
    HARNESS_VALIDATION_SUMMARY, RpcError, codes, harness_validation_banner, methods, quota_signal,
};
use crate::router::{
    HeadlessModeSelect, ModelSelect, ScratchDir, headless_mode_select, model_select,
};

/// What the probe asks the model.
pub const PROBE_PROMPT: &str = "Reply with the single word OK.";

/// How long selecting the read-only mode may take (as for routed headless
/// sessions); a harness that does not answer just keeps its default mode.
const MODE_SELECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run one isolated test turn on `account` (see the module docs).
///
/// `model` is selected in the harness when given (else the harness's own
/// default runs). The whole probe, harness start included, is bounded by
/// `timeout`. `at` is when the probe started and `latency_ms` how long the
/// turn took, up to its answer, error or timeout (the session teardown that
/// follows is not counted). `trigger` is left for the caller to set.
pub async fn probe_account(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    model: Option<&str>,
    timeout: Duration,
) -> ProbeResult {
    let at = Utc::now();
    let started = Instant::now();
    let mut lease: Option<ProbeLease> = None;
    let outcome =
        tokio::time::timeout(timeout, run_turn(harness, account, model, &mut lease)).await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(lease) = lease {
        lease.finish().await;
    }
    let model = model.map(str::to_string);
    match outcome {
        Ok(Ok(())) => ProbeResult::passed(at, latency_ms, model),
        Ok(Err(text)) => ProbeResult::failed(at, &text, latency_ms, model),
        Err(_) => {
            let text = format!("probe timed out after {}s", timeout.as_secs());
            let mut r = ProbeResult::failed(at, &text, latency_ms, model);
            // Never read as an HTTP status (e.g. "after 429s").
            r.error_class = Some(ProbeErrorClass::Unknown);
            r
        }
    }
}

/// The turn itself. `Err` carries the raw error text. The harness session
/// is parked in `slot` as soon as it exists, so the caller tears it down
/// whether this finishes or is cut off by the timeout.
async fn run_turn(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    model: Option<&str>,
    slot: &mut Option<ProbeLease>,
) -> Result<(), String> {
    // Never inside the data directory (account homes, the vault key).
    let scratch = {
        let cfg = harness.config().current();
        ScratchDir::create(&cfg.acp.scratch_root(), harness.data_dir())
    };
    let scratch = match scratch {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(account = %account.id, error = %e, "probe: no scratch directory");
            return Err("probe working directory unavailable".into());
        }
    };
    let guard = match harness.acquire_session_child(account).await {
        Ok(g) => g,
        Err(AcpError::NeedsSignin { reason, .. }) => {
            return Err(format!("needs sign-in: {reason}"));
        }
        Err(e) => {
            // Server paths and OS errors stay in the server log.
            tracing::debug!(account = %account.id, error = %e, "probe: harness failed to start");
            return Err("harness failed to start".into());
        }
    };
    let child = guard.child().clone();
    let cwd = scratch.path().display().to_string();
    let lease = slot.insert(ProbeLease {
        harness: harness.clone(),
        account_id: account.id.clone(),
        child: child.clone(),
        guard: Some(guard),
        child_sid: None,
        opening: true,
        cancel_first: false,
        scratch: Some(scratch),
    });

    let mut params = json!({"cwd": cwd, "mcpServers": []});
    if let Some(m) = model {
        params["model"] = json!(m);
        params["_meta"] = json!({"model": m});
    }
    let created = child.request(methods::SESSION_NEW, params, None).await;
    lease.opening = false;
    let created = created.map_err(|e| e.message)?;
    let Some(sid) = created
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Err("harness session/new returned no sessionId".into());
    };
    lease.child_sid = Some(sid.clone());

    if let Some(m) = model {
        select_model(&child, &sid, &created, m)
            .await
            .map_err(|e| e.message)?;
    }
    if let Some(mode) = headless_mode_select(&created) {
        let (method, params) = match mode {
            HeadlessModeSelect::SetMode(m) => (
                methods::SESSION_SET_MODE,
                json!({"sessionId": sid, "modeId": m}),
            ),
            HeadlessModeSelect::SetConfigOption { config_id, value } => (
                methods::SESSION_SET_CONFIG_OPTION,
                json!({"sessionId": sid, "configId": config_id, "value": value}),
            ),
        };
        let _ = child
            .request(method, params, Some(MODE_SELECT_TIMEOUT))
            .await;
    }

    // Subscribed before the prompt goes out, so no update is missed.
    let mut rx = child.subscribe(&sid);
    let mut params = json!({
        "sessionId": sid,
        "prompt": [{"type": "text", "text": PROBE_PROMPT}],
    });
    if let Some(m) = model {
        params["_meta"] = json!({"model": m});
    }
    lease.cancel_first = true;
    let prompt = child.request(methods::SESSION_PROMPT, params, None);
    tokio::pin!(prompt);
    let provider = account.provider;
    let mut signal: Option<String> = None;
    let answer = loop {
        tokio::select! {
            r = &mut prompt => break r,
            ev = rx.recv() => match ev {
                Some(ev) => on_event(&child, provider, ev, &mut signal),
                // Unsubscribed elsewhere: only the answer is left.
                None => break (&mut prompt).await,
            },
        }
    };
    lease.cancel_first = false;
    // Every update the harness sent before its answer is already queued.
    while let Ok(ev) = rx.try_recv() {
        on_event(&child, provider, ev, &mut signal);
    }
    if let Some(text) = signal {
        return Err(text);
    }
    answer.map(drop).map_err(|e| e.message)
}

/// Handle one harness event during the probe turn: answer flushes, refuse
/// agent->client requests, and keep the first limit or verification signal.
fn on_event(
    child: &AcpChild,
    provider: SubscriptionProvider,
    ev: ChildEvent,
    signal: &mut Option<String>,
) {
    match ev {
        ChildEvent::Flush(done) => {
            let _ = done.send(());
        }
        ChildEvent::Request { id, method, .. } => child.respond(id, headless_answer(&method)),
        ChildEvent::Notification { method, params } => {
            if method != methods::SESSION_UPDATE || signal.is_some() {
                return;
            }
            let Some(update) = params.get("update") else {
                return;
            };
            if harness_validation_banner(provider, update).is_some() {
                // The banner holds a one-time sign-in link: never kept.
                *signal = Some(HARNESS_VALIDATION_SUMMARY.to_string());
            } else if let Some(q) = quota_signal(provider, update) {
                *signal = Some(q);
            }
        }
    }
}

/// Answer for an agent->client request: nobody is there to approve anything
/// (the same answers a headless routed session gives).
fn headless_answer(method: &str) -> Result<Value, RpcError> {
    if method == methods::REQUEST_PERMISSION {
        Ok(json!({"outcome": {"outcome": "cancelled"}}))
    } else if method.starts_with("fs/") {
        Err(RpcError::new(
            codes::FORBIDDEN,
            "file system access is not available to headless sessions",
        ))
    } else {
        Err(RpcError::method_not_found(method))
    }
}

/// Select `model` on the new session the way the router does: through the
/// advertised model option when it offers `model`, else `session/set_model`,
/// each falling back to the other once when the harness lacks the method.
async fn select_model(
    child: &AcpChild,
    sid: &str,
    created: &Value,
    model: &str,
) -> Result<(), RpcError> {
    match model_select(created, model) {
        ModelSelect::AlreadySet => Ok(()),
        ModelSelect::ConfigOption { config_id } => {
            match set_option(child, sid, &config_id, model).await {
                Ok(_) => Ok(()),
                Err(e) if e.code == codes::INVALID_PARAMS || e.code == codes::METHOD_NOT_FOUND => {
                    set_model(child, sid, model).await.map(drop)
                }
                Err(e) => Err(e),
            }
        }
        ModelSelect::SetModel { fallback_config_id } => match set_model(child, sid, model).await {
            Ok(_) => Ok(()),
            Err(e) if e.code == codes::METHOD_NOT_FOUND => match fallback_config_id {
                Some(config_id) => set_option(child, sid, &config_id, model).await.map(drop),
                None => Err(e),
            },
            Err(e) => Err(e),
        },
    }
}

async fn set_model(child: &AcpChild, sid: &str, model: &str) -> Result<Value, RpcError> {
    child
        .request(
            methods::SESSION_SET_MODEL,
            json!({"sessionId": sid, "modelId": model}),
            None,
        )
        .await
}

async fn set_option(
    child: &AcpChild,
    sid: &str,
    config_id: &str,
    model: &str,
) -> Result<Value, RpcError> {
    child
        .request(
            methods::SESSION_SET_CONFIG_OPTION,
            json!({"sessionId": sid, "configId": config_id, "value": model}),
            None,
        )
        .await
}

/// The probe's harness session, released together however the probe ends:
/// the turn is cancelled if it may still run, the session is closed inside
/// the harness, its count on the harness ends, the harness recycle policy
/// runs, and the scratch directory goes. [`ProbeLease::finish`] does it
/// inline; dropping an unfinished lease spawns the same teardown.
struct ProbeLease {
    harness: Arc<HarnessManager>,
    account_id: String,
    child: Arc<AcpChild>,
    /// `None` once torn down.
    guard: Option<ChildSessionGuard>,
    /// The harness session id, once `session/new` returned one.
    child_sid: Option<String>,
    /// `session/new` was sent but never answered: the harness may hold a
    /// session the probe cannot name.
    opening: bool,
    /// The turn may still be running: cancel it before closing.
    cancel_first: bool,
    scratch: Option<ScratchDir>,
}

impl ProbeLease {
    /// The teardown, taken once (`None` when already taken).
    fn teardown(&mut self) -> Option<BoxFuture<'static, ()>> {
        let guard = self.guard.take()?;
        if std::mem::take(&mut self.opening) {
            self.child.note_unclosed_session();
        }
        let child_sid = self.child_sid.take();
        let cancel_first = std::mem::take(&mut self.cancel_first);
        let scratch = self.scratch.take();
        let child = self.child.clone();
        let harness = self.harness.clone();
        let account_id = self.account_id.clone();
        Some(Box::pin(async move {
            if let Some(sid) = child_sid {
                if cancel_first {
                    child.notify(methods::SESSION_CANCEL, json!({"sessionId": sid}));
                }
                child.unsubscribe(&sid);
                let outcome = child.close_session(&sid).await;
                tracing::debug!(account = %account_id, ?outcome, "closed probe session");
            }
            drop(guard);
            harness.after_session_end(&account_id, &child).await;
            drop(scratch);
        }))
    }

    async fn finish(mut self) {
        if let Some(teardown) = self.teardown() {
            teardown.await;
        }
    }
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        let Some(teardown) = self.teardown() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(teardown);
            }
            // No runtime left (process exit): the counts are released with
            // the future; the harness processes end with the manager.
            Err(_) => drop(teardown),
        }
    }
}
