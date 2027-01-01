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
//!   outside the data directory, picks the mode a headless routed session
//!   picks when the harness advertises it, and refuses every agent->client
//!   request (permission prompts are cancelled, file access is denied), so
//!   it can never hang on a question nobody answers. A Claude Code probe has
//!   no tools and leaves no transcript.
//!
//! Which model runs is a [`ProbeModels`]: the harness default, one exact
//! model, or an ordered candidate list. When the harness default itself is
//! refused as a model the account cannot run (a `model_disabled` error,
//! e.g. Antigravity's "not available for the current authentication
//! method"), the models the session advertises are tried next, by
//! [`probe_preference`], one per base model and never the refused one
//! again in any effort form (the session's model is its model option's
//! value, else ACP's `models.currentModelId`, each only when it names a
//! model rather than `default`), only well-formed ids the
//! caller's plan filter accepts, within the same [`MAX_PROBE_MODEL_TRIES`]. With candidates, the ones the new
//! session does not advertise are skipped when its model list offers at
//! least one of them (see [`offers`]; a list offering none leaves them all,
//! in order), and a model the harness rejects (a [`ProbeErrorClass::ModelDisabled`]
//! error from `session/new`, the selection or the turn) gives way to the
//! next one in the same session, at most [`MAX_PROBE_MODEL_TRIES`] models
//! in all, inside the one timeout. A candidate list never falls back to the
//! harness default.
//!
//! A turn fails when `session/new`, the model selection or `session/prompt`
//! returns an error, or when the harness reports a limit, asks for account
//! verification or says the account is banned inside the turn (an error
//! frame or Antigravity's quota, verification or Terms of Service ban
//! banner), even if the prompt itself then ends normally. Beyond those
//! banners, the reply text is not checked. Error text is classified and
//! scrubbed by [`ProbeResult::failed`]; the verification banner (which
//! carries a one-time sign-in link) is never used as text, only
//! [`HARNESS_VALIDATION_SUMMARY`], and the ban banner only as
//! [`HARNESS_TOS_BAN_SUMMARY`] (a `tos_suspended` failure).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::future::BoxFuture;
use pill_router_core::AccountConfig;
use pill_router_core::SubscriptionProvider;
use pill_router_core::account_health::{ProbeErrorClass, ProbeResult, classify_probe_error_for};
pub use pill_router_core::catalog::model_base;
use pill_router_core::catalog::{discovered_model_id_ok, lists_model};
use serde_json::{Value, json};

use crate::error::AcpError;
use crate::harness::{AcpChild, ChildEvent, ChildSessionGuard, HarnessManager};
use crate::protocol::{
    HARNESS_TOS_BAN_SUMMARY, HARNESS_VALIDATION_SUMMARY, RpcError, codes, harness_tos_ban_banner,
    harness_validation_banner, methods, quota_signal,
};
use crate::router::{
    EffortPlan, HeadlessModeSelect, ModelSelect, ScratchDir, config_option, config_option_values,
    headless_mode_select, headless_session_meta, model_select_explicit,
};

/// What the probe asks the model.
pub const PROBE_PROMPT: &str = "Reply with the single word OK.";

/// How long selecting the headless mode may take (as for routed headless
/// sessions); a harness that does not answer just keeps its default mode.
const MODE_SELECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Most models one probe tries (the first included).
pub const MAX_PROBE_MODEL_TRIES: usize = 3;

/// Model-id fragments a probe prefers, lightest first, for `provider`: a
/// candidate's rank is the first fragment its id contains (none: last).
pub fn probe_preference(provider: SubscriptionProvider) -> &'static [&'static str] {
    match provider {
        SubscriptionProvider::Antigravity => &["flash-lite", "flash", "gemini"],
        SubscriptionProvider::ClaudeCode => &["haiku", "sonnet"],
        SubscriptionProvider::Codex => &["mini", "spark"],
        SubscriptionProvider::Muse | SubscriptionProvider::Grok => &[],
    }
}

/// `model`'s rank by [`probe_preference`] (lower first), read from its
/// base model (an effort such as `/minimal` never counts as `mini`).
pub fn probe_rank(provider: SubscriptionProvider, model: &str) -> usize {
    let m = model_base(model);
    let prefs = probe_preference(provider);
    prefs
        .iter()
        .position(|p| m.contains(p))
        .unwrap_or(prefs.len())
}

/// `models` in order, the first of each base model ([`model_base`]) ahead
/// of the other effort forms of a base already listed (in their order), so
/// a base the harness refuses takes one try, not several.
pub fn distinct_bases_first(models: Vec<String>) -> Vec<String> {
    let (mut firsts, mut rest): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for m in models {
        if offers(&firsts, &m) {
            rest.push(m);
        } else {
            firsts.push(m);
        }
    }
    firsts.extend(rest);
    firsts
}

/// Which model ids a probe may move on to beyond the ones it was given
/// (the account's plan filter, see [`probe_account_filtered`]).
pub type ModelFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Which model a probe runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProbeModels {
    /// The harness's own default model (nothing is selected); if the
    /// harness refuses it as a model the account cannot run, the session's
    /// advertised models follow (see the module docs).
    #[default]
    HarnessDefault,
    /// Exactly this model, as a caller asked: no advertised-model check and
    /// no fallback (the harness decides).
    Exact(String),
    /// These models, most preferred first (never empty): the ones the
    /// session's model list does not offer are skipped when it offers any,
    /// and on a model rejection the next one is tried (see the module docs).
    Candidates(Vec<String>),
}

impl ProbeModels {
    /// The model tried first (`None`: the harness default).
    pub fn first(&self) -> Option<&str> {
        match self {
            Self::HarnessDefault => None,
            Self::Exact(m) => Some(m),
            Self::Candidates(c) => c.first().map(String::as_str),
        }
    }
}

/// Run one isolated test turn on `account` (see the module docs).
///
/// `model` is selected in the harness when given (exactly that model, no
/// fallback), else the harness's own default runs. See
/// [`probe_account_with`].
pub async fn probe_account(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    model: Option<&str>,
    timeout: Duration,
) -> ProbeResult {
    let models = match model {
        Some(m) => ProbeModels::Exact(m.to_string()),
        None => ProbeModels::HarnessDefault,
    };
    probe_account_with(harness, account, &models, timeout).await
}

/// Run one isolated test turn on `account` on `models` (see the module
/// docs). The whole probe, harness start included, is bounded by
/// `timeout`. `at` is when the probe started and `latency_ms` how long the
/// turn took, up to its answer, error or timeout (the session teardown that
/// follows is not counted). `model` is the model that ran last (the one
/// that answered, or the last one tried), `None` when none was selected.
/// `trigger` is left for the caller to set.
pub async fn probe_account_with(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    models: &ProbeModels,
    timeout: Duration,
) -> ProbeResult {
    probe_account_filtered(harness, account, models, None, timeout).await
}

/// [`probe_account_with`], where the models a refused harness default
/// gives way to (ids the harness itself lists) are only ones `allow`
/// accepts (`None`: any well-formed id).
pub async fn probe_account_filtered(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    models: &ProbeModels,
    allow: Option<ModelFilter>,
    timeout: Duration,
) -> ProbeResult {
    let at = Utc::now();
    let started = Instant::now();
    let mut lease: Option<ProbeLease> = None;
    let mut ran: Option<String> = None;
    let mut probed: Option<String> = None;
    let outcome = tokio::time::timeout(
        timeout,
        run_turn(
            harness,
            account,
            models,
            allow.as_ref(),
            &mut lease,
            &mut ran,
            &mut probed,
        ),
    )
    .await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(lease) = lease {
        lease.finish().await;
    }
    match outcome {
        Ok(Ok(())) => ProbeResult::passed(at, latency_ms, ran),
        Ok(Err(text)) => ProbeResult::failed_on(at, &text, latency_ms, ran, probed.as_deref()),
        Err(_) => {
            let text = format!("probe timed out after {}s", timeout.as_secs());
            let mut r = ProbeResult::failed(at, &text, latency_ms, ran);
            // Never read as an HTTP status (e.g. "after 429s").
            r.error_class = Some(ProbeErrorClass::Unknown);
            r
        }
    }
}

/// The model ids a `session/new` result advertises: `models.availableModels`
/// ids and the values of its model config option, without the `default`
/// placeholder. `None` when it advertises none (nothing to check against).
pub fn advertised_models(created: &Value) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for m in created
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(id) = ["modelId", "id"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str))
        {
            out.push(id.to_string());
        }
    }
    if let Some(opt) = config_option(created, "model") {
        out.extend(config_option_values(opt).into_iter().map(str::to_string));
    }
    out.retain(|m| !m.trim().is_empty() && !m.trim().eq_ignore_ascii_case("default"));
    (!out.is_empty()).then_some(out)
}

/// The model a `session/new` result says the session is on: its model
/// option's `currentValue`, else ACP's `models.currentModelId`, each taken
/// only when it names a model (not blank, not the `default` placeholder),
/// so an option left on `default` still finds the model in `models`.
pub fn current_model(created: &Value) -> Option<String> {
    let named = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("default"))
            .map(str::to_string)
    };
    named(config_option(created, "model").and_then(|opt| opt.get("currentValue")))
        .or_else(|| named(created.pointer("/models/currentModelId")))
}

/// Whether `advertised` offers `model` (the shared rule, see
/// [`lists_model`]): the same id (ignoring case), also when either side
/// carries an effort, as a `/<effort>` suffix (one entry per effort) or a
/// `-<effort>` suffix (the Antigravity variant form): a session listing
/// the bare `gemini-4-neon` (effort set apart) offers `gemini-4-neon-low`.
pub fn offers(advertised: &[String], model: &str) -> bool {
    lists_model(advertised.iter().map(String::as_str), model)
}

/// Whether a failed step's error says the model is not available, so the
/// next candidate may be tried. `model` is the model the step ran on, when
/// known: an error saying that very model does not exist counts too (see
/// [`classify_probe_error_for`]).
fn model_rejected(text: &str, model: Option<&str>) -> bool {
    classify_probe_error_for(text, model) == ProbeErrorClass::ModelDisabled
}

/// The turn itself. `Err` carries the raw error text. The harness session
/// is parked in `slot` as soon as it exists, so the caller tears it down
/// whether this finishes or is cut off by the timeout; `ran` always holds
/// the model being tried, and `probed` the model the current step runs on
/// when known (`ran`, else the harness default the session named), which
/// its error is classified against.
async fn run_turn(
    harness: &Arc<HarnessManager>,
    account: &AccountConfig,
    models: &ProbeModels,
    allow: Option<&ModelFilter>,
    slot: &mut Option<ProbeLease>,
    ran: &mut Option<String>,
    probed: &mut Option<String>,
) -> Result<(), String> {
    // The models still to try, the current one first; `fallback`: later
    // ones may follow a model rejection and unadvertised ones are skipped.
    let (mut queue, fallback): (Vec<String>, bool) = match models {
        ProbeModels::HarnessDefault => (Vec::new(), false),
        ProbeModels::Exact(m) => (vec![m.clone()], false),
        ProbeModels::Candidates(c) => {
            let mut q: Vec<String> = Vec::new();
            for m in c.iter().map(|m| m.trim()).filter(|m| !m.is_empty()) {
                if !q.iter().any(|x| x == m) {
                    q.push(m.to_string());
                }
            }
            if q.is_empty() {
                return Err("model is not available: no probe model to try".into());
            }
            (q, true)
        }
    };
    let mut fallback = fallback;
    // Every model sent to the harness so far, in order (at most
    // MAX_PROBE_MODEL_TRIES, `budget` once a refused harness default took
    // one of them).
    let mut tried: Vec<String> = Vec::new();
    let mut budget = MAX_PROBE_MODEL_TRIES;
    // Give up on the current model for the next one, when allowed.
    let next_model = |fallback: bool,
                      budget: usize,
                      queue: &mut Vec<String>,
                      tried: &[String],
                      text: &str|
     -> bool {
        if fallback
            && queue.len() > 1
            && tried.len() < budget
            && model_rejected(text, queue.first().map(String::as_str))
        {
            let gone = queue.remove(0);
            tracing::debug!(account = %account.id, model = %gone, "probe: model rejected, trying the next one");
            true
        } else {
            false
        }
    };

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

    // A session asked for the first model; one that refuses it is retried
    // on the next (it holds no session to close).
    let created = loop {
        let model = queue.first().cloned();
        *ran = model.clone();
        probed.clone_from(&model);
        tried.extend(model.clone());
        let mut params = json!({"cwd": cwd, "mcpServers": []});
        if let Some(m) = &model {
            params["model"] = json!(m);
        }
        let meta = headless_session_meta(account.provider, model.as_deref());
        if meta.as_object().is_some_and(|m| !m.is_empty()) {
            params["_meta"] = meta;
        }
        lease.opening = true;
        let created = child.new_session(params).await;
        lease.opening = false;
        match created {
            Ok(c) => break c,
            Err(e) if next_model(fallback, budget, &mut queue, &tried, &e.message) => continue,
            Err(e) => return Err(e.message),
        }
    };
    let Some(sid) = created
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Err("harness session/new returned no sessionId".into());
    };
    lease.child_sid = Some(sid.clone());

    if fallback {
        // Only the models the session offers, when it lists any of them;
        // a list naming none of them (aliases, ids it accepts unlisted)
        // leaves the order as it is and the harness decides.
        if let Some(adv) = advertised_models(&created) {
            let offered: Vec<String> = queue.iter().filter(|m| offers(&adv, m)).cloned().collect();
            if !offered.is_empty() {
                queue = offered;
            }
        }
        // Never more than MAX_PROBE_MODEL_TRIES models in all: the model
        // the session was opened on counts once, every other one more.
        let current = usize::from(queue.first() == ran.as_ref());
        queue.truncate(current + MAX_PROBE_MODEL_TRIES.saturating_sub(tried.len()));
        if queue.is_empty() {
            return Err(format!(
                "model is not available: the probe tried its limit of {} models ({}), each refused or not offered by the session",
                MAX_PROBE_MODEL_TRIES,
                tried.join(", ")
            ));
        }
    }

    let mut mode_set = false;
    let mut rx = None;
    // The model the session is known to be on: the one its `session/new`
    // result names (its model option's value, else `models.currentModelId`),
    // until a select moves it (or may have).
    let mut on = current_model(&created);
    let provider = account.provider;
    // What follows a refused harness default: the session's own models by
    // preference (then as listed), one per base model, never the one it
    // opened on in any effort form, only well-formed ids `allow` accepts.
    let mut after_default: Vec<String> = Vec::new();
    if matches!(models, ProbeModels::HarnessDefault)
        && let Some(adv) = advertised_models(&created)
    {
        let refused: Vec<String> = on.iter().cloned().collect();
        for m in adv {
            let m = m.trim();
            if discovered_model_id_ok(m)
                && !offers(&refused, m)
                && !offers(&after_default, m)
                && allow.is_none_or(|f| f(m))
            {
                after_default.push(m.to_string());
            }
        }
        after_default.sort_by_key(|m| probe_rank(provider, m));
        after_default.truncate(MAX_PROBE_MODEL_TRIES - 1);
    }
    loop {
        let model = queue.first().cloned();
        if *ran != model {
            *ran = model.clone();
            tried.extend(model.clone());
        }
        *probed = model.clone().or_else(|| on.clone());
        match attempt(
            &child,
            &sid,
            &created,
            model.as_deref(),
            &mut on,
            &mut mode_set,
            &mut rx,
            lease,
            provider,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(text) if next_model(fallback, budget, &mut queue, &tried, &text) => continue,
            // The harness default refused: the session's own models follow
            // (the default counts as one try).
            Err(text)
                if model.is_none()
                    && !after_default.is_empty()
                    && model_rejected(&text, on.as_deref()) =>
            {
                tracing::debug!(account = %account.id, "probe: harness default model rejected, trying the advertised ones");
                queue = std::mem::take(&mut after_default);
                budget = MAX_PROBE_MODEL_TRIES - 1;
                fallback = true;
                continue;
            }
            Err(text) => return Err(text),
        }
    }
}

/// One model's turn on the probe session: select `model` (when given and
/// the session is not known to be on it already; `on` tracks that), set
/// the headless mode (once per session) and a Grok model's lowest effort,
/// then run the prompt. `Err` carries the raw error text.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    child: &Arc<AcpChild>,
    sid: &str,
    created: &Value,
    model: Option<&str>,
    on: &mut Option<String>,
    mode_set: &mut bool,
    rx: &mut Option<tokio::sync::mpsc::Receiver<ChildEvent>>,
    lease: &mut ProbeLease,
    provider: SubscriptionProvider,
) -> Result<(), String> {
    if let Some(m) = model
        && on.as_deref() != Some(m)
    {
        // A failed select leaves the session on an unknown model.
        *on = None;
        select_model(child, sid, created, m)
            .await
            .map_err(|e| e.message)?;
        *on = Some(m.to_string());
    }
    if !std::mem::replace(mode_set, true)
        && let Some(mode) = headless_mode_select(provider, created)
    {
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

    if provider == SubscriptionProvider::Grok {
        // The CLI would run the check at the effort last set on any session.
        // Best effort, like the mode.
        let options_current = *on == current_model(created);
        EffortPlan::lowest(created, options_current, on.as_deref())
            .apply(child, sid)
            .await;
    }

    // Subscribed before the first prompt goes out, so no update is missed.
    let rx = rx.get_or_insert_with(|| child.subscribe(sid));
    let mut params = json!({
        "sessionId": sid,
        "prompt": [{"type": "text", "text": PROBE_PROMPT}],
    });
    if let Some(m) = model {
        params["_meta"] = json!({"model": m});
    }
    lease.cancel_first = true;
    let prompt = child.prompt(params);
    tokio::pin!(prompt);
    let mut signal: Option<String> = None;
    let answer = loop {
        tokio::select! {
            r = &mut prompt => break r,
            ev = rx.recv() => match ev {
                Some(ev) => on_event(child, provider, ev, &mut signal),
                // Unsubscribed elsewhere: only the answer is left.
                None => break (&mut prompt).await,
            },
        }
    };
    lease.cancel_first = false;
    // Every update the harness sent before its answer is already queued.
    while let Ok(ev) = rx.try_recv() {
        on_event(child, provider, ev, &mut signal);
    }
    if let Some(text) = signal {
        return Err(text);
    }
    answer.map(drop).map_err(|e| e.message)
}

/// Handle one harness event during the probe turn: answer flushes, refuse
/// agent->client requests, and keep the first limit, verification or ban
/// signal.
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
            } else if harness_tos_ban_banner(provider, update).is_some() {
                // Google disabled the account for a Terms of Service
                // violation; the turn still ends normally.
                *signal = Some(HARNESS_TOS_BAN_SUMMARY.to_string());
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

/// Select `model` on the session the way the router does: through the
/// advertised model option when it offers `model`, else `session/set_model`,
/// each falling back to the other once when the harness lacks the method.
/// Always sent: the caller skips it when the session is on `model`.
async fn select_model(
    child: &AcpChild,
    sid: &str,
    created: &Value,
    model: &str,
) -> Result<(), RpcError> {
    match model_select_explicit(created, model) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn created(option: Option<&str>, current_model_id: Option<&str>) -> Value {
        let mut v = json!({"sessionId": "s"});
        if let Some(cv) = option {
            v["configOptions"] = json!([{
                "id": "model", "category": "model", "type": "select",
                "currentValue": cv, "options": [{"value": "m", "name": "m"}],
            }]);
        }
        if let Some(id) = current_model_id {
            v["models"] = json!({"currentModelId": id, "availableModels": []});
        }
        v
    }

    #[test]
    fn current_model_falls_back_past_a_default_or_blank_option() {
        let cases = [
            // The option names a model: it wins.
            (Some("opt-x"), Some("ids-y"), Some("opt-x")),
            (Some(" opt-x "), None, Some("opt-x")),
            // The option says nothing: `currentModelId` follows.
            (Some("default"), Some("ids-y"), Some("ids-y")),
            (Some("DEFAULT"), Some(" ids-y "), Some("ids-y")),
            (Some(""), Some("ids-y"), Some("ids-y")),
            (Some("  "), Some("ids-y"), Some("ids-y")),
            (None, Some("ids-y"), Some("ids-y")),
            // Neither names one.
            (Some("default"), Some("default"), None),
            (Some(""), Some(" "), None),
            (None, None, None),
        ];
        for (option, id, want) in cases {
            assert_eq!(
                current_model(&created(option, id)).as_deref(),
                want,
                "{option:?} / {id:?}"
            );
        }
    }
}
