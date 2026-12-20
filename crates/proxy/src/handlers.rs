//! Axum handlers for the `/v1/*` data plane.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use pill_router_core::routing::extract_session_key;
use pill_router_core::{ApiDialect, CallerIdentity, ErrorCaller};
use serde_json::Value;

use crate::dialect;
use crate::engine::{Endpoint, RequestCtx, error_response, handle, json_response};
use crate::oauth::CodexClientHeaders;
use crate::state::ProxyState;

/// Header marking a request private/unlogged.
pub const PRIVATE_HEADER: &str = "x-pill-private";

/// Mount the data plane. Auth is layered by the caller; when enabled it inserts
/// a [`CallerIdentity`] request extension.
///
/// Request bodies up to `server.max_body_bytes` (default 64 MiB) are accepted
/// on these routes (axum's 2 MiB default would reject large multimodal turns):
/// [`ProxyState::body_limit`], fixed when the state was built.
pub fn router(state: ProxyState) -> Router {
    let limit = state.body_limit;
    Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/responses", post(responses))
        .route("/v1/responses/compact", post(compact))
        .route("/v1/alpha/search", post(search))
        .route("/v1/images/generations", post(images))
        .route("/v1/models", get(models))
        .route("/v1/capabilities", get(capabilities))
        .layer(axum::extract::DefaultBodyLimit::max(limit))
        .with_state(state)
}

/// The body, or the client's error for one that could not be read: over
/// the enforced body limit ([`ProxyState::body_limit`], not the live
/// `server.max_body_bytes`), the same dialect-shaped JSON 413
/// (`input_too_large`) as too much inline media, never the framework's
/// bare text.
fn read_body(
    state: &ProxyState,
    client: ApiDialect,
    body: Result<Bytes, BytesRejection>,
) -> Result<Bytes, Response> {
    body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            let limit = state.body_limit as u64;
            crate::media::too_large_response(client, limit, "request body")
        } else {
            error_response(
                client,
                e.status(),
                "invalid_request_error",
                &format!("could not read the request body: {}", e.body_text()),
            )
        }
    })
}

fn is_private(headers: &HeaderMap, caller: &Option<CallerIdentity>) -> bool {
    let header = headers
        .get(PRIVATE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false);
    header || caller.as_ref().is_some_and(|c| c.private)
}

async fn dispatch(
    state: ProxyState,
    endpoint: Endpoint,
    headers: HeaderMap,
    caller: Option<CallerIdentity>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let client = endpoint.client_dialect();
    let body = match read_body(&state, client, body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                client,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("invalid JSON body: {e}"),
            );
        }
    };
    let Some(model) = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return error_response(
            client,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing `model`",
        );
    };
    let lookup = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let session = extract_session_key(None, lookup, Some(&value));
    let error_caller = ErrorCaller::from_request(lookup, session.as_ref());
    let client_stream = !endpoint.is_json_passthrough()
        && value
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let ctx = RequestCtx {
        endpoint,
        body_len: body.len(),
        model,
        private: is_private(&headers, &caller),
        session,
        client_stream,
        anthropic_beta: headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        client_headers: if endpoint == Endpoint::Search {
            CodexClientHeaders::from_headers(&headers)
        } else {
            CodexClientHeaders::default()
        },
        error_caller,
        caller,
        body: value,
    };
    handle(&state, ctx).await
}

async fn messages(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    dispatch(s, Endpoint::Messages, h, c.map(|e| e.0), b).await
}

async fn chat(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    dispatch(s, Endpoint::ChatCompletions, h, c.map(|e| e.0), b).await
}

async fn responses(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    dispatch(s, Endpoint::Responses, h, c.map(|e| e.0), b).await
}

async fn compact(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    dispatch(s, Endpoint::Compact, h, c.map(|e| e.0), b).await
}

/// Codex's standalone web search (`web.run`): non-streaming JSON, routed by
/// its top-level `model` like `/v1/responses`.
async fn search(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    dispatch(s, Endpoint::Search, h, c.map(|e| e.0), b).await
}

async fn images(
    State(s): State<ProxyState>,
    h: HeaderMap,
    c: Option<Extension<CallerIdentity>>,
    b: Result<Bytes, BytesRejection>,
) -> Response {
    let caller = c.map(|e| e.0);
    let b = match read_body(&s, ApiDialect::OpenaiChat, b) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let value: Value = match serde_json::from_slice(&b) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                dialect::error_body(
                    pill_router_core::ApiDialect::OpenaiChat,
                    "invalid_request_error",
                    &format!("invalid JSON body: {e}"),
                ),
            );
        }
    };
    let private = is_private(&h, &caller);
    let lookup = |name: &str| {
        h.get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    // Images carry no session key: only the client family is recorded.
    let error_caller = ErrorCaller::from_request(lookup, None);
    crate::images::handle_images(&s, value, caller, private, error_caller).await
}

/// The routes this caller may use, with live health; never cached (it
/// reflects live target state and the caller's model restrictions).
async fn models(State(s): State<ProxyState>, c: Option<Extension<CallerIdentity>>) -> Response {
    let caller = c.map(|e| e.0);
    no_store(crate::report::models_list(&s, caller.as_ref()))
}

/// Read-only discovery for client setup; never cached (it reflects live
/// account state and the caller's model restrictions).
async fn capabilities(
    State(s): State<ProxyState>,
    c: Option<Extension<CallerIdentity>>,
) -> Response {
    let caller = c.map(|e| e.0);
    no_store(crate::capabilities::capabilities(&s, caller.as_ref()))
}

/// `200 OK` JSON with `Cache-Control: no-store`. `Json` answers 500 itself if
/// serialization ever fails.
fn no_store(body: impl serde::Serialize) -> Response {
    let mut r = (StatusCode::OK, axum::Json(body)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
