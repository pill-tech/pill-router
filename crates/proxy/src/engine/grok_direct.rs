//! The attempt on a Grok account connected to xAI directly (its
//! `http_oauth_enabled` is on): one `/v1/responses` request on the plan
//! endpoint the Grok CLI itself uses.
//!
//! Text, images and function tools only. Images go inline, as the CLI sends
//! them: the router fetches a remote one first. Compaction, web search, hosted
//! tools, file ids and other media are declined before the account's sign-in
//! is read. A failure moves on to the next target like any other: the request
//! is never handed to the account's CLI instead.
//!
//! The account may be removed, or its switch turned off, while a request is on
//! its way: the live config is asked before each step that reads the sign-in,
//! sends it or blames the account ([`cut_off`]).
//!
//! What xAI answers was not seen on the wire: the error shapes are from its
//! public CLI source, and the rules for its words are those the CLI's own
//! errors are read by ([`pill_router_core::grok::refusal`]).

use pill_router_core::grok::{CLI_TOO_OLD, Refusal, error_words, refusal, token};
use pill_router_core::routing::HarnessRejection;
use pill_router_core::secret::{redact_data_urls, redact_secret, redact_url_queries};
use pill_router_core::times::reset_in_text;

use super::*;
use crate::oauth::{GrokCall, OAuthTarget, grok_target, normalize_grok_body};

const WIRE: ApiDialect = ApiDialect::OpenaiResponses;

/// What xAI said of a request, as it may be kept and shown: without the access
/// tokens it was sent with, link queries or the images it held.
fn cleaned(text: &str, tokens: &[SecretString]) -> String {
    let text = tokens.iter().fold(text.to_string(), |text, token| {
        redact_secret(&text, token.expose())
    });
    redact_data_urls(&redact_url_queries(&text))
}

/// Why nothing that a request still on its way brings back counts for the
/// account `id`: it was removed, or is no longer connected directly. By the
/// config as it is now.
pub(super) fn cut_off(state: &ProxyState, id: &str) -> Option<&'static str> {
    match state.config.current().account(id) {
        None => Some("the account was removed"),
        Some(a) if a.provider != SubscriptionProvider::Grok || !a.http_oauth_enabled => {
            Some("the account is no longer connected directly")
        }
        Some(_) => None,
    }
}

/// What a request was sent with, by which the errors inside its reply are read.
pub(super) struct Asked {
    /// The access tokens, taken out of xAI's words.
    pub tokens: Vec<SecretString>,
    pub model: String,
}

/// The code in front of xAI's words (`code: words`), in lowercase with its
/// hyphens as underscores, as the stream's decoder knows codes; whether it had
/// hyphens; and the words.
fn split_code(msg: &str) -> (String, bool, &str) {
    match msg.split_once(": ") {
        Some((code, words)) if !code.contains(char::is_whitespace) => (
            code.to_ascii_lowercase().replace('-', "_"),
            code.contains('-'),
            words,
        ),
        _ => (String::new(), false, msg),
    }
}

/// The kind and words of an error inside a reply, from what the stream's
/// decoder made of it, which does not know a code with hyphens: such an error
/// is read again, without the model names in `mask`. There is no HTTP status,
/// so the plan is used up only if the words say so as strictly as with a 403,
/// or the code itself is one of a quota or of credit. Never
/// [`ErrorKind::Auth`]: only the CLI says that an account is signed out.
pub(super) fn settle_error(
    kind: ErrorKind,
    msg: &str,
    mask: &[String],
    asked: &Asked,
) -> (ErrorKind, String) {
    use crate::canonical::{classify_error_text, classify_error_text_masking};
    let msg = cleaned(msg, &asked.tokens);
    if kind == ErrorKind::CallerStalled {
        return (kind, msg);
    }
    let (code, hyphens, words) = split_code(&msg);
    let kind = match code.as_str() {
        "unauthenticated" => ErrorKind::Auth,
        "invalid_argument" | "invalid_request" => ErrorKind::Invalid,
        _ if hyphens => {
            let ids: Vec<&str> = mask.iter().map(String::as_str).collect();
            classify_error_text_masking(&code, words, &ids)
        }
        _ => kind,
    };
    if kind == ErrorKind::Invalid {
        let kind = match lacks_model(&msg, &asked.model) {
            true => ErrorKind::Transient,
            false => kind,
        };
        return (kind, msg);
    }
    let limit = |kind| {
        use ErrorKind::*;
        matches!(kind, QuotaExhausted | CreditReservation | CreditExhausted)
    };
    let kind = match refusal(&msg, Some(403), false, false) {
        Refusal::Spent => ErrorKind::QuotaExhausted,
        Refusal::Prompt(_) => ErrorKind::Invalid,
        _ if limit(kind) => {
            match code.contains("credit") || limit(classify_error_text(&code, "")) {
                true => ErrorKind::QuotaExhausted,
                false => ErrorKind::Transient,
            }
        }
        about => match kind {
            ErrorKind::Auth => ErrorKind::Transient,
            // About the model, for now or for good ([`refuses_model`]):
            // another account may have it.
            ErrorKind::Other if about == Refusal::Model => ErrorKind::Transient,
            kind => kind,
        },
    };
    (kind, msg)
}

/// Whether a settled error inside a reply says that the plan does not have
/// `model`. "The model is not available right now" does not: that passes.
pub(super) fn refuses_model(kind: ErrorKind, msg: &str, model: &str) -> bool {
    kind == ErrorKind::Transient
        && (refusal(msg, None, false, false) == Refusal::Model || lacks_model(msg, model))
}

/// Whether an error inside a reply says of `model` itself what an HTTP 400
/// would have to ([`names_missing_model`]), under a code that is not one of a
/// passing fault (`server_error`).
fn lacks_model(msg: &str, model: &str) -> bool {
    let (code, ..) = split_code(msg);
    names_missing_model(msg, model)
        && crate::canonical::classify_error_text(&code, "") != ErrorKind::Transient
}

/// Keep `model` off an account whose plan does not have it, as when its CLI
/// says so, and only that model. `on`: the account's id, its target key and
/// the model.
pub(super) fn keep_model_off(
    state: &ProxyState,
    caller: ErrorCaller,
    on: (&str, &str, &str),
    status: Option<StatusCode>,
    text: &str,
) {
    let (account_id, target_key, model) = on;
    record_error(
        state,
        caller,
        ErrorProvenance::Upstream,
        model,
        Some(target_key),
        status.map(|s| s.as_u16()),
        "model_unsupported",
        text,
    );
    let (lock_for, reason) = HarnessRejection::Excluded.lock();
    state.router.observe_rejection(
        &account_model_key(account_id, model),
        LockKind::Hard,
        Some(lock_for),
        None,
        reason,
    );
}

/// Whether an invalid request that reads like a model refusal is one, a 400 or
/// the same inside a reply: it says of `model` itself that it does not exist,
/// is not found or is not the account's to use.
/// One about a parameter or a tool is the client's to fix, and must not keep
/// the account off the model.
fn names_missing_model(text: &str, model: &str) -> bool {
    const QUOTES: [char; 3] = ['\'', '"', '`'];
    let (text, model) = (text.to_ascii_lowercase(), model.to_ascii_lowercase());
    if model.is_empty() {
        return false;
    }
    text.match_indices(&model).any(|(at, _)| {
        let (before, rest) = text.split_at(at);
        let word = rest.split_whitespace().next().unwrap_or_default();
        // All of the id, not the start of a longer one.
        if !crate::canonical::mentions_model_id(word, &model) {
            return false;
        }
        let before = before.trim_end_matches(QUOTES).trim_end();
        let after = rest[model.len()..].trim_start_matches(QUOTES);
        let lacks = ["model not found:", "model does not exist:"];
        if lacks.iter().any(|p| before.ends_with(p)) {
            return true;
        }
        let before = before.trim_end_matches(':');
        if !before.ends_with("model") {
            return false;
        }
        let says = [
            " does not exist",
            " not found",
            " was not found",
            " is not found",
        ];
        // "The model x does not exist or your team does not have access to
        // it": of the model as long as nothing else was named since.
        let same = after.split(['.', ';', ':', '\'', '"', '`']).next();
        says.iter().any(|p| after.starts_with(p))
            || ["access to model", "access to the model"]
                .iter()
                .any(|p| before.ends_with(p))
            || same.is_some_and(|s| s.contains("access to it"))
    })
}

/// What xAI said, as the rest of the router is told it.
struct Words {
    /// Its first paragraph, with its code in front, without link queries.
    text: String,
    /// The same without the code, when the code is a refused permission: a
    /// refused prompt has that code too.
    bare: Option<String>,
    /// It said more than one paragraph.
    more: bool,
}

impl Words {
    fn of(body: &str, tokens: &[SecretString]) -> Self {
        // Cleaned once its JSON is read: a token may be escaped in it.
        let (code, words) = error_words(body);
        let code = code.map(|c| cleaned(&c, tokens));
        let words = cleaned(&words, tokens);
        let (first, rest) = words.split_once("\n\n").unwrap_or((&words, ""));
        let first = first.trim().to_string();
        let text = match &code {
            Some(c) if first.is_empty() => c.clone(),
            Some(c) => format!("{c}: {first}"),
            None => first.clone(),
        };
        let denied = code.is_some_and(|c| c.to_ascii_lowercase().contains("permission"));
        Self {
            text,
            bare: denied.then_some(first),
            more: !rest.trim().is_empty(),
        }
    }

    fn about(&self, status: StatusCode) -> Refusal<'_> {
        let status = Some(status.as_u16());
        match refusal(&self.text, status, false, self.more) {
            Refusal::Other => match self.bare.as_deref() {
                Some(t) => match refusal(t, status, false, self.more) {
                    said @ Refusal::Prompt(_) => said,
                    _ => Refusal::Other,
                },
                None => Refusal::Other,
            },
            about => about,
        }
    }
}

impl<'a> Engine<'a> {
    pub(super) async fn attempt_grok(&mut self, acct: &'a AccountConfig) -> Outcome {
        let key = account_key(&acct.id);
        self.trying(&key, Transport::Http);
        // All of this before the sign-in is read.
        if self.ctx.endpoint.is_json_passthrough() {
            self.passthrough_declined = true;
            return Outcome::Next(self.ctx.endpoint.unsupported("on this account type"));
        }
        let taken = pill_router_core::ModalitySet::LEGACY;
        if !self.media.kinds.media().is_subset_of(taken) || self.media_blocked(&key, false, false) {
            return self.media_skip(&key);
        }
        let (state, cfg, ctx) = (self.state, self.cfg, self.ctx);
        let model = state
            .router
            .harness_model_for(cfg, &self.plan.model, acct)
            .unwrap_or_else(|| self.plan.model.clone());
        let target = Target {
            key: key.clone(),
            upstream_dialect: Some(WIRE),
            upstream_model: model.clone(),
            api: None,
            account: Some(acct),
        };
        let family = target.family();
        let built = self
            .upstream_body(
                WIRE,
                &model,
                family,
                false,
                true,
                dialect::ChatExtras::default(),
                Some(&acct.id),
            )
            .await;
        let mut body = match built {
            Ok((b, _)) => b,
            Err(e) => return self.body_error(&key, e, false),
        };
        let now = state.router.now();
        let listed = state
            .router
            .catalog()
            .account_efforts(cfg, &acct.id, &model, now);
        let efforts: Vec<&str> = match &listed {
            Some(l) => l.iter().map(String::as_str).collect(),
            None => crate::capabilities::builtin_grok_efforts(&model)
                .map(|(known, _)| known.to_vec())
                .unwrap_or_default(),
        };
        normalize_grok_body(&mut body, &efforts, |sealed| {
            state.reasoning_issuer.issued_by(sealed, &acct.id, now)
        });
        // Every speed runs at standard here.
        self.speed_used = self.speed.map(|_| speed::STANDARD);

        let mut cred = match self.grok_sign_in(acct, &target).await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let version = state.router.cli_versions().get(&acct.id);
        let build = |cred: &OAuthCredential| -> Result<OAuthTarget, pill_router_core::CoreError> {
            let call = GrokCall {
                model: &model,
                client_version: &version,
                session: ctx.session.as_ref().map(|s| s.value.as_str()),
            };
            grok_target(acct, cred, &cfg.pollers, call)
        };
        let mut to = match build(&cred) {
            Ok(t) => t,
            Err(e) => return Outcome::Next(e.to_string()),
        };
        self.note_outbound_json(TransportKind::HttpOauth, WIRE, &model, None, &body);
        let bytes = body.to_string().into_bytes();
        let timeouts = Timeouts::for_secs(600);
        let mut asked_again = false;
        let mut tokens = vec![token_of(&cred)];
        loop {
            if let Some(o) = self.grok_cut_off(acct) {
                return o;
            }
            let sent_at = state.router.now();
            let started = tokio::time::Instant::now();
            let (deadline, _) = self.attempt_deadline(timeouts.first_progress);
            let sent = send(
                state,
                Destination::Account,
                &to.url,
                &to.headers,
                bytes.clone(),
                deadline,
                None,
            )
            .await;
            // Before anything reads what went wrong: it is not held against an
            // account that is no longer asked this way.
            if !matches!(&sent, Sent::Ok(_))
                && let Some(o) = self.grok_cut_off(acct)
            {
                return o;
            }
            let refused_token = matches!(&sent, Sent::Status(StatusCode::UNAUTHORIZED, ..));
            // One resend, and only with another token.
            if refused_token
                && !std::mem::replace(&mut asked_again, true)
                && let Some(r) = state.refresher()
            {
                use pill_router_core::CoreError;
                let sent_with = cred.access_token.expose();
                let other = r.refresh_after_unauthorized(&acct.id, sent_with);
                let other = self.before_deadline(other).await;
                match other {
                    Ok(Ok(fresh)) if another_token(&fresh, &cred) => {
                        cred = fresh;
                        match build(&cred) {
                            Ok(t) => to = t,
                            Err(e) => return Outcome::Next(e.to_string()),
                        }
                        tokens.push(token_of(&cred));
                        continue;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e @ CoreError::NoCredential(_))) => {
                        return self.grok_signed_out(acct, &e.to_string());
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(account = %acct.id, error = %e, "no other Grok token after a 401");
                    }
                    Err(late) => return late,
                }
                if let Some(o) = self.grok_cut_off(acct) {
                    return o;
                }
            }
            match &sent {
                Sent::Status(status, headers, text) => {
                    if *status == StatusCode::UPGRADE_REQUIRED {
                        state.router.cli_versions().refused(&acct.id, &version);
                    }
                    let refusal = (*status, headers, text.as_str());
                    return self.grok_refused(acct, &target, sent_at, &tokens, refusal);
                }
                Sent::Ok(_) => state.router.cli_versions().accepted(&acct.id),
                Sent::Network(_) => {}
            }
            let result = self
                .finish_http(
                    &target,
                    sent,
                    sent_at,
                    started,
                    false,
                    &[],
                    None,
                    &mut None,
                    None,
                    timeouts,
                    deadline,
                    &tokens,
                )
                .await;
            return match result {
                Ok(o) => o,
                Err((kind, _, _, text)) => {
                    self.grok_stream_failed(acct, &target, sent_at, kind, &text)
                }
            };
        }
    }

    /// What to do instead of anything more with `acct`, if the route it was
    /// planned on is out of date ([`cut_off`]): the next target is tried, and
    /// the account is not blamed for anything.
    fn grok_cut_off(&self, acct: &AccountConfig) -> Option<Outcome> {
        cut_off(self.state, &acct.id).map(|why| Outcome::Next(why.into()))
    }

    /// Wait for the account's CLI no longer than the request itself may take.
    /// A renewal that has begun goes on without it.
    async fn before_deadline<T>(&self, asked: impl Future<Output = T>) -> Result<T, Outcome> {
        let Some(deadline) = self.request_deadline else {
            return Ok(asked.await);
        };
        let late = "request deadline passed while waiting for the Grok CLI to renew its token";
        tokio::time::timeout_at(deadline, asked)
            .await
            .map_err(|_| Outcome::Next(late.into()))
    }

    /// The account's sign-in with a token that has not ended, renewed by its
    /// CLI first when it is about to. A token known to have ended is never
    /// used, whatever else fails.
    async fn grok_sign_in(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
    ) -> Result<OAuthCredential, Outcome> {
        use pill_router_core::CoreError;
        let state = self.state;
        if let Some(o) = self.grok_cut_off(acct) {
            return Err(o);
        }
        let read = match state.refresher() {
            Some(r) => self.before_deadline(r.fresh(&acct.id)).await?,
            None => state
                .db
                .account_credential_secret(&state.vault, &acct.id)
                .and_then(|s| {
                    s.ok_or_else(|| CoreError::NoCredential("no stored credential".into()))
                })
                .and_then(|s| OAuthCredential::from_secret(&s)),
        };
        let why = match read {
            Ok(c) => match token(c.access_token.expose()) {
                Ok(t) if !t.ends_by(Utc::now()) => return Ok(c),
                Ok(_) => "its Grok token has ended".to_string(),
                Err(e) => e.to_string(),
            },
            Err(e @ CoreError::NoCredential(_)) => {
                return Err(self.grok_signed_out(acct, &e.to_string()));
            }
            Err(e) => e.to_string(),
        };
        // Nothing to lock for what the route did not know yet.
        if let Some(o) = self.grok_cut_off(acct) {
            return Err(o);
        }
        let now = state.router.now();
        self.reject(target, now, ErrorKind::Transient, None, None, &why);
        Err(Outcome::Next(why))
    }

    /// The account's CLI is signed out: it needs a sign-in. The check that
    /// starts with it is what stores that and tells its owner.
    fn grok_signed_out(&self, acct: &AccountConfig, why: &str) -> Outcome {
        if let Some(o) = self.grok_cut_off(acct) {
            return o;
        }
        let state = self.state;
        let now = state.router.now();
        state
            .router
            .quotas()
            .update(&acct.id, acct.provider, now, |q| {
                q.needs_signin = true;
                q.updated_at = now;
            });
        state.check_refused_account(&acct.id);
        record_error(
            state,
            self.ctx.error_caller,
            ErrorProvenance::Local,
            &self.plan.model,
            Some(&account_key(&acct.id)),
            None,
            "needs_signin",
            why,
        );
        Outcome::Next("account needs a sign-in".into())
    }

    /// xAI refused the request with an HTTP status.
    fn grok_refused(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        sent_at: DateTime<Utc>,
        tokens: &[SecretString],
        (status, headers, body): (StatusCode, &HeaderMap, &str),
    ) -> Outcome {
        let words = Words::of(body, tokens);
        let text = words.text.as_str();
        let now = self.state.router.now();
        let reject = |kind, retry, msg: &str| {
            self.reject(target, sent_at, kind, Some(status), retry, msg);
            Outcome::Next(msg.to_string())
        };
        let retry = retry_hint(headers, body);
        match words.about(status) {
            // Its CLI has no other token either, or there is none to ask.
            Refusal::SignIn => {
                self.state.check_refused_account(&acct.id);
                reject(ErrorKind::Transient, None, text)
            }
            Refusal::Spent => {
                let retry = retry.or_else(|| reset_in_text(text, now).map(|at| at - now));
                reject(ErrorKind::QuotaExhausted, retry, text)
            }
            Refusal::Short => reject(ErrorKind::Transient, retry, text),
            Refusal::Prompt(said) => self.grok_refused_prompt(target, Some(status), said),
            Refusal::Model
                if status != StatusCode::BAD_REQUEST
                    || names_missing_model(text, &target.upstream_model) =>
            {
                self.grok_model_refused(acct, target, Some(status), text)
            }
            Refusal::Model | Refusal::Other => match status {
                StatusCode::UPGRADE_REQUIRED => reject(ErrorKind::Transient, None, CLI_TOO_OLD),
                // Never a needed sign-in by itself.
                StatusCode::FORBIDDEN => reject(ErrorKind::Transient, retry, text),
                _ => match self.status_kind(target, status, headers, body, &[]) {
                    ErrorKind::Invalid => Outcome::Client(error_response(
                        self.client(),
                        status,
                        "invalid_request_error",
                        text,
                    )),
                    ErrorKind::CreditReservation | ErrorKind::CreditExhausted => {
                        reject(ErrorKind::QuotaExhausted, retry, text)
                    }
                    kind => reject(kind, retry, text),
                },
            },
        }
    }

    /// The request never got an answer, or the reply began with an error, which
    /// [`settle_error`] has read.
    fn grok_stream_failed(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        sent_at: DateTime<Utc>,
        kind: ErrorKind,
        msg: &str,
    ) -> Outcome {
        if let Some(o) = self.grok_cut_off(acct) {
            return o;
        }
        if kind == ErrorKind::Invalid {
            let said = match refusal(msg, Some(403), false, false) {
                Refusal::Prompt(said) => said,
                _ => msg,
            };
            return self.grok_refused_prompt(target, None, said);
        }
        if refuses_model(kind, msg, &target.upstream_model) {
            return self.grok_model_refused(acct, target, None, msg);
        }
        let now = self.state.router.now();
        let retry = reset_in_text(msg, now)
            .filter(|_| kind == ErrorKind::QuotaExhausted)
            .map(|at| at - now);
        self.reject(target, sent_at, kind, None, retry, msg);
        Outcome::Next(msg.to_string())
    }

    /// The request itself was refused: answered, with no lock and no other
    /// account tried.
    fn grok_refused_prompt(
        &self,
        target: &Target<'_>,
        status: Option<StatusCode>,
        said: &str,
    ) -> Outcome {
        self.record_rejection(target, ErrorKind::Invalid, status, said);
        Outcome::Client(self.invalid_request(None, said, WIRE))
    }

    /// The plan does not have the model: only this model is kept off the
    /// account.
    fn grok_model_refused(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        status: Option<StatusCode>,
        text: &str,
    ) -> Outcome {
        let on = (acct.id.as_str(), target.key.as_str(), &*self.plan.model);
        keep_model_off(self.state, self.ctx.error_caller, on, status, text);
        self.grok_model_unsupported()
    }

    /// What the client is told when no other account has the model either.
    pub(super) fn grok_model_unsupported(&self) -> Outcome {
        Outcome::ModelUnsupported {
            response: error_response(
                self.client(),
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("this Grok plan does not have model `{}`", self.ctx.model),
            ),
            reason: HarnessRejection::Excluded.lock().1.to_string(),
        }
    }
}

/// The access token in `cred`, or nothing: then there was no request with it.
fn token_of(cred: &OAuthCredential) -> SecretString {
    token(cred.access_token.expose()).map_or_else(|_| SecretString::new(""), |t| t.key)
}

/// Whether two sign-in files hold different tokens. The CLI also rewrites the
/// file around the same one.
fn another_token(a: &OAuthCredential, b: &OAuthCredential) -> bool {
    match (
        token(a.access_token.expose()),
        token(b.access_token.expose()),
    ) {
        (Ok(a), Ok(b)) => a.key.expose() != b.key.expose(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_inside_a_reply_has_one_kind_and_holds_no_secret() {
        use ErrorKind::*;
        let asked = Asked {
            tokens: vec!["at-1/0123456789".into()],
            model: "grok-9".into(),
        };
        let mask = ["grok-quota".to_string()];
        let of = |kind, msg: &str| settle_error(kind, msg, &mask, &asked);
        for (raw, msg, want) in [
            (
                Auth,
                "permission-denied: I'm sorry, I can't help with that.",
                Invalid,
            ),
            (Auth, "permission-denied: unauthorized region", Transient),
            (Other, "unknown: You have hit your limit", QuotaExhausted),
            // What the decoder makes of a word is no used-up plan; a code is.
            (CreditExhausted, "x: out of it", Transient),
            (
                QuotaExhausted,
                "server_error: could not read the quota service, try again",
                Transient,
            ),
            (
                QuotaExhausted,
                "insufficient_quota: see the docs",
                QuotaExhausted,
            ),
            (
                CreditExhausted,
                "insufficient_credits: see the docs",
                QuotaExhausted,
            ),
            // Codes with hyphens, which the decoder gives up on.
            (Other, "insufficient-quota: see the docs", QuotaExhausted),
            (Other, "payment-required: see the docs", QuotaExhausted),
            (
                Other,
                "resource-exhausted: The model is at its limit, retry shortly",
                Transient,
            ),
            (Other, "Rate-Limit-Exceeded: wait", Transient),
            (Other, "not-known: for grok-quota", Other),
            (Other, "unauthenticated: token expired", Transient),
            (Other, "not a-code: unauthorized", Other),
            (Other, "invalid-argument: image is too large", Invalid),
            (Other, "invalid-argument: no such timeout", Invalid),
            // This very model is missing, or another one.
            (
                Other,
                "invalid-argument: The model grok-9 does not exist",
                Transient,
            ),
            (
                Invalid,
                "invalid_request_error: Model not found: grok-9",
                Transient,
            ),
            (
                Other,
                "invalid-argument: The model grok-9-fast does not exist",
                Invalid,
            ),
            (Other, "x: The model is not available right now", Transient),
            (
                Transient,
                "server_error: The model g-beta is overloaded",
                Transient,
            ),
            (
                Other,
                "x: The model 'g' requires a Grok subscription.",
                Transient,
            ),
            (Other, "x: something else", Other),
            (CallerStalled, "You have hit your limit", CallerStalled),
        ] {
            let (kind, text) = of(raw, msg);
            assert_eq!((kind, text.as_str()), (want, msg));
            // Settled once: reading it again changes nothing.
            assert_eq!(of(kind, &text), (kind, text), "{msg}");
        }
        let held = "x: at-1\\/0123456789 of data:image/png;base64,iVBO at https://x.test/a?b=c";
        let (_, text) = of(Other, held);
        assert_eq!(
            text,
            "x: [REDACTED] of data:[redacted] at https://x.test/a?[redacted]"
        );
    }

    #[test]
    fn only_a_plan_without_the_model_keeps_it_off() {
        let lacks = |m: &str| refuses_model(ErrorKind::Transient, m, "grok-9");
        for missing in [
            "x: The model 'g' requires a Grok subscription.",
            "invalid-argument: The model grok-9 does not exist",
            "not-found: The model grok-9 does not exist",
        ] {
            assert!(lacks(missing), "{missing}");
        }
        for passing in [
            "server_error: The model grok-9 does not exist",
            "x: The model grok-9-fast does not exist",
            "server_error: The model is not available right now, please try again later.",
            "server_error: The model grok-5-beta is overloaded",
            "x: No access to this model today",
        ] {
            assert!(!lacks(passing), "{passing}");
        }
    }

    #[test]
    fn a_400_is_about_the_model_only_if_it_says_so_of_that_model() {
        for text in [
            "The model grok-5 does not exist",
            "x: The model `grok-5` does not exist or your team does not have access to it.",
            "Model 'Grok-5' not found",
            "Model grok-5 was not found.",
            "Model not found: grok-5",
            "Your team does not have access to model grok-5.",
            "No access to the model \"grok-5\"",
        ] {
            assert!(names_missing_model(text, "grok-5"), "{text}");
        }
        for text in [
            "The model grok-5-fast does not exist",
            "The model grok-5.1 does not exist",
            "No access to model grok-5-fast",
            "Invalid schema for function 'access_mcp_resource' on model grok-5",
            "Model grok-5: tool_choice function 'read_file' not found in tools",
            "Model grok-5 cannot call 'f': it has no access to it",
            "Argument not supported on this model: grok-5",
            "function 'grok-5' not found",
            "",
        ] {
            assert!(!names_missing_model(text, "grok-5"), "{text}");
        }
        assert!(!names_missing_model("The model  does not exist", ""));
    }
}
