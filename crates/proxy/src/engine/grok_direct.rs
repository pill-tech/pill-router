//! The attempt on a Grok account connected to xAI directly (its
//! `http_oauth_enabled` is on): one `/v1/responses` request on the plan
//! endpoint the Grok CLI itself uses.
//!
//! Text and function tools only. Compaction, web search, hosted tools, file
//! ids, images and other media are declined before the account's sign-in is
//! read. A failure moves on to the next target like any other: the request is
//! never handed to the account's CLI instead.
//!
//! What xAI answers was not seen on the wire: the error shapes are from its
//! public CLI source, and the rules for its words are those the CLI's own
//! errors are read by ([`pill_router_core::grok::refusal`]).

use pill_router_core::grok::{Refusal, error_words, refusal, token};
use pill_router_core::routing::HarnessRejection;
use pill_router_core::secret::redact_url_queries;
use pill_router_core::times::reset_in_text;

use super::*;
use crate::oauth::{GrokCall, OAuthTarget, grok_target, normalize_grok_body};

const WIRE: ApiDialect = ApiDialect::OpenaiResponses;

/// What an account shows when xAI no longer takes the version of its CLI.
const CLI_TOO_OLD: &str = "xAI refused this Grok CLI version: update the Grok CLI";

/// What an error inside a reply is about. It has no HTTP status, so it is read
/// as strictly as a 403, where a single word never counts.
fn read_stream_error(msg: &str) -> Refusal<'_> {
    refusal(msg, Some(403), false, false)
}

/// The kind of an error inside a reply that began, from what the stream's
/// decoder made of it. Never [`ErrorKind::Auth`]: only the CLI says that an
/// account is signed out.
pub(super) fn stream_error_kind(kind: ErrorKind, msg: &str) -> ErrorKind {
    if matches!(kind, ErrorKind::Invalid | ErrorKind::CallerStalled) {
        return kind;
    }
    match read_stream_error(msg) {
        Refusal::Spent => ErrorKind::QuotaExhausted,
        Refusal::Prompt(_) => ErrorKind::Invalid,
        _ => match kind {
            ErrorKind::CreditReservation | ErrorKind::CreditExhausted => ErrorKind::QuotaExhausted,
            ErrorKind::Auth => ErrorKind::Transient,
            kind => kind,
        },
    }
}

/// Whether a 400 that reads like a model refusal is one: it names `model` and
/// says the account cannot have it. One about a parameter the model does not
/// take is the client's to fix, and must not keep the account off the model.
fn names_missing_model(text: &str, model: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains(&model.to_ascii_lowercase())
        && ["exist", "not found", "access"]
            .iter()
            .any(|p| t.contains(p))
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
    fn of(body: &str) -> Self {
        let (code, words) = error_words(body);
        let (first, rest) = words.split_once("\n\n").unwrap_or((&words, ""));
        let first = redact_url_queries(first.trim());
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
        if !self.media.kinds.media().is_empty() || self.media_blocked(&key, false, false) {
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
                false,
                dialect::ChatExtras::default(),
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
        loop {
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
            // One resend, and only with another token.
            if let Sent::Status(StatusCode::UNAUTHORIZED, ..) = &sent
                && !std::mem::replace(&mut asked_again, true)
                && let Some(r) = state.refresher()
            {
                match r
                    .refresh_after_unauthorized(&acct.id, cred.access_token.expose())
                    .await
                {
                    Ok(fresh) if another_token(&fresh, &cred) => {
                        cred = fresh;
                        match build(&cred) {
                            Ok(t) => to = t,
                            Err(e) => return Outcome::Next(e.to_string()),
                        }
                        continue;
                    }
                    Ok(_) => {}
                    Err(e @ pill_router_core::CoreError::NoCredential(_)) => {
                        return self.grok_signed_out(acct, &e.to_string());
                    }
                    Err(e) => {
                        tracing::warn!(account = %acct.id, error = %e, "no other Grok token after a 401");
                    }
                }
            }
            if let Sent::Status(status, headers, text) = &sent {
                let refusal = (*status, headers, text.as_str());
                return self.grok_refused(acct, &target, sent_at, &cred, refusal);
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
                )
                .await;
            return match result {
                Ok(o) => o,
                Err((kind, _, _, text)) => {
                    let text = without_token(&text, &cred);
                    self.grok_stream_failed(acct, &target, sent_at, kind, &text)
                }
            };
        }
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
        let read = match state.refresher() {
            Some(r) => r.fresh(&acct.id).await,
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
            // Removed since the route was planned: nothing to lock.
            Err(e @ CoreError::NotFound(_)) => return Err(Outcome::Next(e.to_string())),
            Err(e) => e.to_string(),
        };
        let now = state.router.now();
        self.reject(target, now, ErrorKind::Transient, None, None, &why);
        Err(Outcome::Next(why))
    }

    /// The account's CLI is signed out: it needs a sign-in. The check that
    /// starts with it is what stores that and tells its owner.
    fn grok_signed_out(&self, acct: &AccountConfig, why: &str) -> Outcome {
        let state = self.state;
        if state.config.current().account(&acct.id).is_some() {
            let now = state.router.now();
            let quotas = state.router.quotas();
            quotas.update(&acct.id, acct.provider, now, |q| {
                q.needs_signin = true;
                q.updated_at = now;
            });
            state.check_refused_account(&acct.id);
        }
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
        cred: &OAuthCredential,
        (status, headers, body): (StatusCode, &HeaderMap, &str),
    ) -> Outcome {
        let body = &without_token(body, cred);
        let words = Words::of(body);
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
                StatusCode::UPGRADE_REQUIRED => {
                    // Shown until the next good check.
                    let _ = self
                        .state
                        .db
                        .set_account_check_failed(&acct.id, CLI_TOO_OLD);
                    reject(ErrorKind::Transient, None, CLI_TOO_OLD)
                }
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

    /// The request never got an answer, or the reply began with an error.
    fn grok_stream_failed(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        sent_at: DateTime<Utc>,
        kind: ErrorKind,
        msg: &str,
    ) -> Outcome {
        match read_stream_error(msg) {
            Refusal::Prompt(said) => return self.grok_refused_prompt(target, None, said),
            Refusal::Model if kind != ErrorKind::Invalid => {
                return self.grok_model_refused(acct, target, None, msg);
            }
            _ => {}
        }
        match stream_error_kind(kind, msg) {
            ErrorKind::Invalid => self.grok_refused_prompt(target, None, msg),
            kind => {
                self.reject(target, sent_at, kind, None, None, msg);
                Outcome::Next(msg.to_string())
            }
        }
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
    /// account, as when its CLI says so.
    fn grok_model_refused(
        &self,
        acct: &AccountConfig,
        target: &Target<'_>,
        status: Option<StatusCode>,
        text: &str,
    ) -> Outcome {
        record_error(
            self.state,
            self.ctx.error_caller,
            ErrorProvenance::Upstream,
            &self.plan.model,
            Some(&target.key),
            status.map(|s| s.as_u16()),
            "model_unsupported",
            text,
        );
        let (lock_for, reason) = HarnessRejection::Excluded.lock();
        self.state.router.observe_rejection(
            &account_model_key(&acct.id, &self.plan.model),
            LockKind::Hard,
            Some(lock_for),
            None,
            reason,
        );
        Outcome::ModelUnsupported {
            response: error_response(
                self.client(),
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("this Grok plan does not have model `{}`", self.ctx.model),
            ),
            reason: reason.to_string(),
        }
    }
}

/// `text` with the access token it may repeat taken out: what xAI says of a
/// token goes to the error log and may reach a client.
fn without_token(text: &str, cred: &OAuthCredential) -> String {
    match token(cred.access_token.expose()) {
        Ok(t) => text.replace(t.key.expose(), pill_router_core::REDACTED),
        Err(_) => text.to_string(),
    }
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
