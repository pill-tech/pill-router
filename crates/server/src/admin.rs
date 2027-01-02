//! Admin REST API (`/api/*`) for the Web Portal. Thin HTTP mapping over the
//! same [`ControlPlane`] the MCP server uses, so both surfaces stay in parity.

use axum::Json;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use pill_router_core::config::{ApiAuthMode, McpAuthMode, PortalAuthMode};
use pill_router_core::storage::{McpScope, NewApiKey};
use pill_router_core::times::plausible_time;
use pill_router_mcp::ControlError;
use pill_router_mcp::control::ControlPlane;
use pill_router_mcp::redact::redact;

use crate::auth::{
    AuthState, DeviceId, PasswordChange, hash_password, sign_in_required, verify_password,
};

#[derive(Clone)]
pub struct AdminState {
    pub control: Arc<ControlPlane>,
    pub auth: AuthState,
}

pub(crate) fn ok(mut v: Value) -> Response {
    redact(&mut v);
    Json(v).into_response()
}

pub(crate) fn err(e: ControlError) -> Response {
    let status = StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({"error": e.body()}))).into_response()
}

/// Admin handlers merge path params into JSON bodies; anything but an object
/// is a client error, never a panic.
fn object_body(body: Value) -> Result<Value, Response> {
    if body.is_object() {
        Ok(body)
    } else {
        Err(err(ControlError::Invalid(
            "request body must be a JSON object".into(),
        )))
    }
}

/// An optional JSON object body: empty (or only whitespace) is `{}`.
fn optional_object_body(body: &[u8]) -> Result<Value, Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(body)
        .map_err(|_| err(ControlError::Invalid("request body must be JSON".into())))
        .and_then(object_body)
}

fn respond(r: Result<Value, ControlError>) -> Response {
    match r {
        Ok(v) => ok(v),
        Err(e) => err(e),
    }
}

/// Routes that require a portal session when portal auth is on.
pub fn protected_routes(state: AdminState) -> axum::Router {
    axum::Router::new()
        .route("/api/overview", get(overview))
        .route("/api/quotas", get(quotas))
        .route("/api/forecast", get(forecast))
        .route("/api/resets", get(resets))
        .route("/api/resets/{id}/spend", post(reset_spend))
        .route("/api/resets/policy", post(reset_policy).put(reset_policy))
        .route("/api/models", get(models))
        .route("/api/models/refresh", post(models_refresh))
        .route(
            "/api/models/{model}",
            get(model_get).put(model_set).delete(delete_model_route),
        )
        .route("/api/accounts", get(accounts))
        .route("/api/accounts/signin/providers", get(signin_providers))
        .route("/api/accounts/signin/start", post(signin_start))
        .route("/api/accounts/signin/complete", post(signin_complete))
        .route(
            "/api/accounts/{id}",
            axum::routing::patch(account_toggle).delete(account_remove),
        )
        .route(
            "/api/accounts/{id}/health",
            post(account_health).get(account_health_get),
        )
        .route("/api/accounts/{id}/probe", post(account_probe))
        .route(
            "/api/accounts/{id}/model-locks/clear",
            post(account_model_lock_clear),
        )
        .route("/api/providers", get(providers).post(provider_create))
        .route(
            "/api/providers/{id}",
            axum::routing::put(provider_put).delete(provider_delete),
        )
        .route("/api/providers/{id}/models", get(provider_models))
        .route("/api/providers/{id}/discovery", post(provider_discovery))
        .route("/api/model-sources/{kind}/{id}/models", get(source_models))
        .route("/api/model-sources/{kind}/{id}/add", post(source_add))
        .route("/api/model-sources/{kind}/{id}/remove", post(source_remove))
        .route("/api/model-directory", get(model_directory))
        .route("/api/route/test", post(route_test))
        .route("/api/route/preview", get(route_preview))
        .route("/api/usage", get(usage))
        .route("/api/usage/series", get(usage_series))
        .route(
            "/api/accounts/{id}/usage-history",
            get(crate::usage_study::usage_history),
        )
        .route(
            "/api/usage-study/summary",
            get(crate::usage_study::study_summary),
        )
        .route("/api/errors", get(errors))
        .route("/api/events", get(events))
        .route("/api/diagnostics/cache-recent", get(cache_recent))
        .route("/api/auth/logout-all", post(logout_all))
        .route(
            "/api/auth/settings",
            get(auth_settings).put(auth_settings_put),
        )
        .route("/api/auth/keys", get(keys_list).post(keys_create))
        .route("/api/auth/keys/{id}", delete(keys_delete))
        .route("/api/auth/mcp-tokens", get(mcp_list).post(mcp_create))
        .route("/api/auth/mcp-tokens/{id}", delete(mcp_delete))
        .with_state(state)
}

/// Routes that stay reachable without a session: status, login, and logout,
/// which checks the token itself and clears the cookie of a session already over.
pub fn open_routes(state: AdminState) -> axum::Router {
    axum::Router::new()
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .with_state(state)
}

async fn overview(State(s): State<AdminState>) -> Response {
    let started = std::time::Instant::now();
    let logins = match s.control.login_ends() {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let mut summary = match s.control.quotas_summary_with(&logins).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let summary_ms = started.elapsed().as_secs_f64() * 1000.0;
    let t = std::time::Instant::now();
    let accounts = match s.control.accounts_list_with(&logins).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    tracing::debug!(
        target: "pill_router::timing",
        phase = "overview",
        summary_ms,
        accounts_list_ms = t.elapsed().as_secs_f64() * 1000.0,
        total_ms = started.elapsed().as_secs_f64() * 1000.0,
        "overview built"
    );
    // Promoted to the top level; sent once.
    let (capacity, next_up) = match summary.as_object_mut() {
        Some(m) => (
            m.remove("capacity").unwrap_or(Value::Null),
            m.remove("next_up").unwrap_or(Value::Null),
        ),
        None => (Value::Null, Value::Null),
    };
    ok(json!({
        "capacity": capacity,
        "next_up": next_up,
        "summary": summary,
        "accounts": accounts["accounts"],
    }))
}

async fn quotas(State(s): State<AdminState>) -> Response {
    let logins = match s.control.login_ends() {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let summary = match s.control.quotas_summary_with(&logins).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    let accounts = match s.control.accounts_list_with(&logins).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    ok(json!({
        "models": summary["models"],
        "runway": summary["runway"],
        "accounts": accounts["accounts"],
    }))
}

/// The what-if fields stay text: the control plane validates them (a bad
/// value is a JSON 400, exactly as over MCP).
#[derive(Deserialize)]
struct ForecastQ {
    days: Option<u32>,
    horizon_hours: Option<usize>,
    provider: Option<String>,
    group: Option<String>,
    demand_multiplier: Option<String>,
    /// Comma-separated account ids.
    offline_accounts: Option<String>,
    preview_grant_id: Option<String>,
}

async fn forecast(State(s): State<AdminState>, Query(q): Query<ForecastQ>) -> Response {
    respond(
        s.control
            .quotas_forecast(json!({
                "days": q.days,
                "horizon_hours": q.horizon_hours,
                "provider": q.provider,
                "group": q.group,
                "demand_multiplier": q.demand_multiplier,
                "offline_accounts": q.offline_accounts,
                "preview_grant_id": q.preview_grant_id,
            }))
            .await,
    )
}

async fn resets(State(s): State<AdminState>) -> Response {
    respond(s.control.resets_plan().await)
}

#[derive(Deserialize)]
struct SpendQ {
    /// `1`/`true` previews the spend without making it (validated by the
    /// control plane).
    dry_run: Option<String>,
}

/// `POST /api/resets/{id}/spend[?dry_run=1]`
async fn reset_spend(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Query(q): Query<SpendQ>,
) -> Response {
    respond(
        s.control
            .reset_spend(json!({"grant_id": id, "dry_run": q.dry_run}))
            .await,
    )
}

async fn reset_policy(State(s): State<AdminState>, Json(body): Json<Value>) -> Response {
    let body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.reset_policy_set(body).await)
}

async fn models(State(s): State<AdminState>) -> Response {
    respond(s.control.models_list().await)
}

/// `POST /api/models/refresh`: optional JSON body
/// `{"source_kind"?, "source_id"?}` (an empty body refreshes every source).
async fn models_refresh(State(s): State<AdminState>, body: axum::body::Bytes) -> Response {
    let body = match optional_object_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.models_catalog_refresh(body).await)
}

async fn model_get(State(s): State<AdminState>, Path(model): Path<String>) -> Response {
    respond(s.control.model_route_get(json!({"model": model})).await)
}

async fn model_set(
    State(s): State<AdminState>,
    Path(model): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["model"] = json!(model);
    respond(s.control.model_route_set(body).await)
}

async fn delete_model_route(State(s): State<AdminState>, Path(model): Path<String>) -> Response {
    respond(s.control.model_route_delete(json!({"model": model})).await)
}

async fn accounts(State(s): State<AdminState>) -> Response {
    respond(s.control.accounts_list().await)
}

async fn signin_providers(State(s): State<AdminState>) -> Response {
    respond(s.control.accounts_signin_providers().await)
}

async fn signin_start(State(s): State<AdminState>, Json(body): Json<Value>) -> Response {
    let body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.account_signin_start(body).await)
}

async fn signin_complete(State(s): State<AdminState>, Json(body): Json<Value>) -> Response {
    let body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.account_signin_complete(body).await)
}

async fn account_toggle(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["account_id"] = json!(id);
    respond(s.control.account_toggle(body).await)
}

async fn account_remove(State(s): State<AdminState>, Path(id): Path<String>) -> Response {
    respond(s.control.account_remove(json!({"account_id": id})).await)
}

async fn account_health(State(s): State<AdminState>, Path(id): Path<String>) -> Response {
    respond(
        s.control
            .account_health_check(json!({"account_id": id}))
            .await,
    )
}

/// One isolated validation turn on the account (POST only, so the portal's
/// CSRF guard applies as it does to `/health`). Optional JSON body
/// `{"model"?}` (an empty body probes on the plan's own models).
async fn account_probe(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let mut body = match optional_object_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["account_id"] = json!(id);
    respond(s.control.account_probe(body).await)
}

/// Clear the lock on one model of the account (POST only, so the portal's
/// CSRF guard applies). JSON body `{"model"}`, the name `model_locks[].model`
/// shows; answers `{cleared, model, account}`.
async fn account_model_lock_clear(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["account_id"] = json!(id);
    respond(s.control.account_model_lock_clear(body).await)
}

/// A live health check changes state (it probes the provider), so it is
/// POST-only; a GET explains how to run it instead of an empty 405.
async fn account_health_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
        Json(json!({"error": {
            "type": "method_not_allowed",
            "message": "use POST /api/accounts/{id}/health with Content-Type: application/json (or X-Pill-Router-CSRF) to run a live health check"
        }})),
    )
        .into_response()
}

async fn providers(State(s): State<AdminState>) -> Response {
    respond(s.control.api_provider_list().await)
}

/// `POST /api/providers`: add only (409 `conflict` on a saved ID). Updates go
/// through `PUT /api/providers/{id}`.
async fn provider_create(State(s): State<AdminState>, Json(body): Json<Value>) -> Response {
    let body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.api_provider_create(body).await)
}

async fn provider_put(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["id"] = json!(id);
    respond(s.control.api_provider_upsert(body).await)
}

#[derive(Deserialize)]
struct RefreshQ {
    refresh: Option<String>,
}

impl RefreshQ {
    fn asked(&self) -> Result<bool, ControlError> {
        match self.refresh.as_deref().map(str::trim) {
            None | Some("" | "0" | "false") => Ok(false),
            Some("1" | "true") => Ok(true),
            Some(_) => Err(ControlError::Invalid(
                "`refresh` must be 1, true, 0 or false".into(),
            )),
        }
    }
}

/// `GET /api/providers/{id}/models[?refresh=1]`: the provider's model list
/// now, for picking a model by hand (see `api_provider_models`).
async fn provider_models(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Query(q): Query<RefreshQ>,
) -> Response {
    let refresh = match q.asked() {
        Ok(r) => r,
        Err(e) => return err(e),
    };
    no_store(respond(
        s.control
            .api_provider_models(json!({"id": id, "refresh": refresh}))
            .await,
    ))
}

/// `POST /api/providers/{id}/discovery` `{"enabled": bool}`: switch the
/// provider's automatic model discovery, and nothing else.
async fn provider_discovery(
    State(s): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    body["id"] = json!(id);
    respond(s.control.api_provider_discovery_set(body).await)
}

/// `GET /api/model-sources/{kind}/{id}/models[?refresh=1]`: a source's
/// models, each with whether it can be added or removed.
async fn source_models(
    State(s): State<AdminState>,
    Path((kind, id)): Path<(String, String)>,
    Query(q): Query<RefreshQ>,
) -> Response {
    no_store(respond(match q.asked() {
        Ok(refresh) => s.control.model_source_models(&kind, &id, refresh).await,
        Err(e) => Err(e),
    }))
}

/// `POST /api/model-sources/{kind}/{id}/add` `{"model", "details"?}`
async fn source_add(
    State(s): State<AdminState>,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    match object_body(body) {
        Ok(body) => respond(s.control.model_source_add(&kind, &id, body).await),
        Err(r) => r,
    }
}

/// `POST /api/model-sources/{kind}/{id}/remove` `{"model"}`
async fn source_remove(
    State(s): State<AdminState>,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    match object_body(body) {
        Ok(body) => respond(s.control.model_source_remove(&kind, &id, body).await),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct DirectoryQ {
    provider: Option<String>,
    q: Option<String>,
    id: Option<String>,
}

/// `GET /api/model-directory?provider=<api id>&q=<text>` or `&id=<exact id>`:
/// a lookup in the models.dev directory.
async fn model_directory(State(s): State<AdminState>, Query(q): Query<DirectoryQ>) -> Response {
    no_store(respond(
        s.control
            .model_directory_find(json!({"provider": q.provider, "q": q.q, "id": q.id}))
            .await,
    ))
}

fn no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    resp
}

async fn provider_delete(State(s): State<AdminState>, Path(id): Path<String>) -> Response {
    respond(s.control.api_provider_delete(json!({"id": id})).await)
}

async fn route_test(State(s): State<AdminState>, Json(body): Json<Value>) -> Response {
    let body = match object_body(body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    respond(s.control.route_test(body).await)
}

#[derive(Deserialize)]
struct PreviewQ {
    model: Option<String>,
    session: Option<String>,
}

/// Read-only route preview (`?model=&session=`).
async fn route_preview(State(s): State<AdminState>, Query(q): Query<PreviewQ>) -> Response {
    respond(
        s.control
            .route_preview(json!({"model": q.model, "session": q.session}))
            .await,
    )
}

#[derive(Deserialize)]
struct HoursQ {
    hours: Option<i64>,
}

async fn usage(State(s): State<AdminState>, Query(q): Query<HoursQ>) -> Response {
    respond(s.control.usage_stats(json!({"hours": q.hours})).await)
}

#[derive(Deserialize)]
struct SeriesQ {
    hours: Option<i64>,
    group: Option<String>,
}

async fn usage_series(State(s): State<AdminState>, Query(q): Query<SeriesQ>) -> Response {
    respond(
        s.control
            .usage_series(json!({"hours": q.hours, "group": q.group}))
            .await,
    )
}

/// Both as text: the control plane validates them (a bad value is a JSON
/// 400, exactly as over MCP).
#[derive(Deserialize)]
struct ErrorsQ {
    limit: Option<String>,
    rollup_hours: Option<String>,
}

/// `GET /api/errors?limit=&rollup_hours=`
async fn errors(State(s): State<AdminState>, Query(q): Query<ErrorsQ>) -> Response {
    respond(
        s.control
            .errors_recent(json!({"limit": q.limit, "rollup_hours": q.rollup_hours}))
            .await,
    )
}

/// Every filter as text: the control plane validates them (a bad value is a
/// JSON 400, exactly as over MCP).
#[derive(Deserialize)]
struct EventsQ {
    limit: Option<String>,
    kind: Option<String>,
    account_id: Option<String>,
    provider: Option<String>,
    since: Option<String>,
    before_id: Option<String>,
}

/// `GET /api/events?limit=&kind=&account_id=&provider=&since=&before_id=`
async fn events(State(s): State<AdminState>, Query(q): Query<EventsQ>) -> Response {
    respond(
        s.control
            .events_recent(json!({
                "limit": q.limit,
                "kind": q.kind,
                "account_id": q.account_id,
                "provider": q.provider,
                "since": q.since,
                "before_id": q.before_id,
            }))
            .await,
    )
}

#[derive(Deserialize)]
struct CacheRecentQ {
    /// Comma-separated client-visible message ids.
    message_ids: Option<String>,
    since_ms: Option<i64>,
    limit: Option<usize>,
}

/// Recent cache diagnostics (see `ControlPlane::diagnostics_cache_recent`).
/// Never cached: the ring changes with every reply.
async fn cache_recent(State(s): State<AdminState>, Query(q): Query<CacheRecentQ>) -> Response {
    let ids: Vec<&str> = q
        .message_ids
        .as_deref()
        .map(|v| v.split(',').collect())
        .unwrap_or_default();
    let mut resp = respond(
        s.control
            .diagnostics_cache_recent(
                json!({"message_ids": ids, "since_ms": q.since_ms, "limit": q.limit}),
            )
            .await,
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    resp
}

// ---------------------------------------------------------------- auth

fn auth_settings_value(s: &AdminState) -> Value {
    let cfg = s.auth.config.current();
    let has_password = s.auth.db.portal_password_hash().ok().flatten().is_some();
    json!({
        "api": cfg.auth.api,
        "portal": cfg.auth.portal,
        "mcp": cfg.auth.mcp,
        "mcp_accept_api_keys": cfg.auth.mcp_accept_api_keys,
        "mcp_open_admin": cfg.auth.mcp_open_admin,
        "portal_password_set": has_password,
    })
}

async fn auth_status(State(s): State<AdminState>, headers: HeaderMap) -> Response {
    let cfg = s.auth.config.current();
    ok(json!({
        "portal_auth": cfg.auth.portal,
        "authenticated": s.auth.portal_authenticated(&headers),
    }))
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

/// The address a sign-in attempt is counted against: one IPv6 client usually
/// has a whole /64, and an IPv4-mapped address is its IPv4 address.
fn client_ip(peer: Option<&ConnectInfo<SocketAddr>>) -> String {
    match peer.map(|c| c.0.ip().to_canonical()) {
        None => "unknown".to_string(),
        Some(IpAddr::V4(ip)) => ip.to_string(),
        Some(IpAddr::V6(ip)) => {
            let net = Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX));
            format!("{net}/64")
        }
    }
}

/// Make the browser that gets `r` a known device of `epoch` (`device` again,
/// or a new one). Without the cookie it only shares the common allowance.
fn remember_device(s: &AdminState, r: &mut Response, epoch: i64, device: Option<DeviceId>) {
    if let Ok(cookie) = s.auth.device_cookie(epoch, device) {
        r.headers_mut().append(header::SET_COOKIE, cookie);
    }
}

async fn login(
    State(s): State<AdminState>,
    peer: Option<axum::extract::Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    if s.auth.config.current().auth.portal == PortalAuthMode::None {
        return ok(json!({"authenticated": true, "portal_auth": "none"}));
    }
    let device = s.auth.known_device(&headers);
    let attempt = match &device {
        Some(d) => s.auth.begin_device_login(d),
        None => s.auth.begin_login(&client_ip(peer.as_ref().map(|e| &e.0))),
    };
    let Some(attempt) = attempt else {
        return err(ControlError::Conflict(
            "too many failed sign-ins; try again in a few minutes".into(),
        ));
    };
    // The epoch first: a password changed after this ends the new session.
    let epoch = s.auth.db.portal_session_epoch();
    let hash = match s.auth.db.portal_password_hash() {
        Ok(Some(h)) => h,
        // No password was checked, so the attempt is no failure either way.
        missing => {
            s.auth.login_succeeded(attempt);
            return err(match missing {
                Ok(_) => ControlError::Invalid(crate::portal_bootstrap::NO_PASSWORD_HINT.into()),
                Err(_) => ControlError::Internal("could not read the portal password".into()),
            });
        }
    };
    let checked = s
        .auth
        .hash_off_thread(move || verify_password(&body.password, &hash))
        .await;
    match checked {
        Ok(true) => s.auth.login_succeeded(attempt),
        Ok(false) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(
                    json!({"error": {"type": "authentication_error", "message": "wrong password"}}),
                ),
            )
                .into_response();
        }
        Err(_) => {
            return err(ControlError::Internal(
                "could not check the password".into(),
            ));
        }
    }
    match epoch
        .map_err(anyhow::Error::from)
        .and_then(|e| Ok((e, s.auth.issue_session_for(e)?)))
    {
        Ok((epoch, (token, expires))) => {
            let mut r = Json(json!({"authenticated": true, "expires_at": expires})).into_response();
            r.headers_mut()
                .insert(header::SET_COOKIE, s.auth.session_cookie(&token, expires));
            remember_device(&s, &mut r, epoch, device);
            r
        }
        Err(_) => err(ControlError::Internal("could not create session".into())),
    }
}

async fn logout(State(s): State<AdminState>, headers: HeaderMap) -> Response {
    let stored =
        AuthState::session_from_headers(&headers).map_or(Ok(()), |t| s.auth.revoke_session(&t));
    let mut r = match stored {
        Ok(()) => Json(json!({"authenticated": false})).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "a portal sign-out could not be stored");
            err(ControlError::Internal(
                "Signed out for now, but this could not be saved. Sign in again and use \"Sign out everywhere\"."
                    .into(),
            ))
        }
    };
    r.headers_mut()
        .insert(header::SET_COOKIE, AuthState::clear_cookie());
    r
}

/// Sign out every portal session (bumps the persistent session epoch). It
/// also ends every known device, so the browser that asked becomes a new one.
async fn logout_all(State(s): State<AdminState>, headers: HeaderMap) -> Response {
    let signed_in = s.auth.portal_signed_in(&headers);
    let Ok(epoch) = s.auth.logout_all() else {
        return err(ControlError::Internal("could not end sessions".into()));
    };
    let mut r = Json(json!({"authenticated": false, "all_sessions_ended": true})).into_response();
    r.headers_mut()
        .insert(header::SET_COOKIE, AuthState::clear_cookie());
    if signed_in {
        remember_device(&s, &mut r, epoch, None);
    }
    r
}

async fn auth_settings(State(s): State<AdminState>) -> Response {
    ok(auth_settings_value(&s))
}

#[derive(Deserialize)]
struct SettingsBody {
    api: Option<ApiAuthMode>,
    portal: Option<PortalAuthMode>,
    mcp: Option<McpAuthMode>,
    mcp_accept_api_keys: Option<bool>,
    mcp_open_admin: Option<bool>,
    /// New portal password (Argon2id hashed; never stored in plaintext).
    password: Option<String>,
}

async fn auth_settings_put(
    State(s): State<AdminState>,
    headers: HeaderMap,
    Json(mut body): Json<SettingsBody>,
) -> Response {
    let mut new_epoch = None;
    if let Some(pw) = body.password.take() {
        match s.auth.hash_off_thread(move || hash_password(&pw)).await {
            Ok(Ok(h)) => {
                // A new password ends every existing session and known device;
                // the browser that set it becomes a new one.
                match s.auth.change_portal_password(&headers, &h) {
                    Ok(PasswordChange::Stored { epoch, signed_in }) => {
                        new_epoch = signed_in.then_some(epoch);
                    }
                    Ok(PasswordChange::SignInRequired) => return sign_in_required(),
                    Ok(PasswordChange::RulesUnknown) => return crate::guard::just_updated(),
                    Err(_) => {
                        return err(ControlError::Internal("could not store password".into()));
                    }
                }
            }
            Ok(Err(e)) => return err(ControlError::Invalid(e.to_string())),
            Err(_) => return err(ControlError::Internal("could not hash password".into())),
        }
    }
    // The password is stored by now, even if the other settings are refused.
    let mut r = apply_auth_settings(&s, body);
    if let Some(epoch) = new_epoch {
        remember_device(&s, &mut r, epoch, None);
    }
    r
}

/// Everything in `body` but the password.
fn apply_auth_settings(s: &AdminState, body: SettingsBody) -> Response {
    if body.portal == Some(PortalAuthMode::Password)
        && s.auth.db.portal_password_hash().ok().flatten().is_none()
    {
        return err(ControlError::Invalid(
            "set a password before enabling portal sign-in".into(),
        ));
    }
    let r = s.auth.config.update(|c| {
        if let Some(v) = body.api {
            c.auth.api = v;
        }
        if let Some(v) = body.portal {
            c.auth.portal = v;
        }
        if let Some(v) = body.mcp {
            c.auth.mcp = v;
        }
        if let Some(v) = body.mcp_accept_api_keys {
            c.auth.mcp_accept_api_keys = v;
        }
        if let Some(v) = body.mcp_open_admin {
            c.auth.mcp_open_admin = v;
        }
        Ok(())
    });
    match r {
        Ok(_) => ok(auth_settings_value(s)),
        Err(e) => err(e.into()),
    }
}

async fn keys_list(State(s): State<AdminState>) -> Response {
    match s.auth.db.list_api_keys() {
        Ok(keys) => ok(json!({"keys": keys})),
        Err(e) => err(e.into()),
    }
}

/// Refuses an expiry outside the years 1970 to 9999: it could not be read
/// back, and what it belongs to would never expire.
fn check_expiry(at: Option<chrono::DateTime<chrono::Utc>>) -> Result<(), ControlError> {
    match at {
        Some(t) if plausible_time(t).is_none() => {
            Err(ControlError::Invalid("`expires_at` is out of range".into()))
        }
        _ => Ok(()),
    }
}

async fn keys_create(State(s): State<AdminState>, Json(body): Json<NewApiKey>) -> Response {
    if body.name.trim().is_empty() {
        return err(ControlError::Invalid("name is required".into()));
    }
    if let Err(e) = check_expiry(body.expires_at) {
        return err(e);
    }
    match s.auth.db.create_api_key(&body) {
        // The plaintext key is returned exactly once, to the operator who created it.
        Ok((rec, plain)) => {
            Json(json!({"key": rec, "secret_once": plain.expose()})).into_response()
        }
        Err(e) => err(e.into()),
    }
}

async fn keys_delete(State(s): State<AdminState>, Path(id): Path<String>) -> Response {
    match s.auth.db.delete_api_key(&id) {
        Ok(true) => ok(json!({"deleted": id})),
        Ok(false) => err(ControlError::NotFound(format!("key `{id}`"))),
        Err(e) => err(e.into()),
    }
}

#[derive(Deserialize)]
struct McpTokenBody {
    name: String,
    scope: McpScope,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

async fn mcp_list(State(s): State<AdminState>) -> Response {
    match s.auth.db.list_mcp_tokens() {
        Ok(t) => ok(json!({"tokens": t})),
        Err(e) => err(e.into()),
    }
}

async fn mcp_create(State(s): State<AdminState>, Json(body): Json<McpTokenBody>) -> Response {
    if body.name.trim().is_empty() {
        return err(ControlError::Invalid("name is required".into()));
    }
    if let Err(e) = check_expiry(body.expires_at) {
        return err(e);
    }
    match s
        .auth
        .db
        .create_mcp_token(&body.name, body.scope, body.expires_at)
    {
        Ok((rec, plain)) => {
            Json(json!({"token": rec, "secret_once": plain.expose()})).into_response()
        }
        Err(e) => err(e.into()),
    }
}

async fn mcp_delete(State(s): State<AdminState>, Path(id): Path<String>) -> Response {
    match s.auth.db.delete_mcp_token(&id) {
        Ok(true) => ok(json!({"deleted": id})),
        Ok(false) => err(ControlError::NotFound(format!("token `{id}`"))),
        Err(e) => err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_ins_are_counted_per_ipv4_address_or_ipv6_64() {
        let client = |ip: &str| {
            client_ip(Some(&ConnectInfo(
                (ip.parse::<IpAddr>().unwrap(), 1).into(),
            )))
        };
        assert_eq!(client("192.0.2.7"), "192.0.2.7");
        assert_eq!(client("::ffff:192.0.2.7"), "192.0.2.7");
        assert_eq!(client("2001:db8:1:2::1"), "2001:db8:1:2::/64");
        assert_eq!(
            client("2001:db8:1:2:ffff:ffff:ffff:ffff"),
            "2001:db8:1:2::/64"
        );
        assert_eq!(client("2001:db8:1:3::1"), "2001:db8:1:3::/64");
        assert_eq!(client_ip(None), "unknown");
    }
}
