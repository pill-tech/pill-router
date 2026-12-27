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
use crate::engine::{Endpoint, RequestCtx, error_response, handle, json_response, priced_body_len};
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
        .route(crate::images::IMAGES_PATH, post(images))
        .route("/v1/models", get(models))
        .route("/v1/capabilities", get(capabilities))
        .merge(crate::sound::routes(limit))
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
        body_len: priced_body_len(client, &value, body.len()),
        model,
        private: is_private(&headers, &caller),
        session,
        client_stream,
        anthropic_beta: headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        // Codex's identity (web search and Codex turns) and its session,
        // window and turn-state headers (Codex turns only; see the engine).
        client_headers: if matches!(
            endpoint,
            Endpoint::Search | Endpoint::Responses | Endpoint::Compact
        ) {
            CodexClientHeaders::from_headers(&headers)
        } else {
            CodexClientHeaders::default()
        },
        error_caller,
        client_product: client_product(lookup),
        caller,
        body: value,
    };
    handle(&state, ctx).await
}

/// Longest product token [`client_product`] keeps.
const MAX_CLIENT_PRODUCT_LEN: usize = 64;

/// The client's product token for log lines: the User-Agent's first token
/// (`codex_cli_rs/0.179.0` of `codex_cli_rs/0.179.0 (Mac OS 15.1; arm64)
/// iTerm.app/3.5`), else the Codex `originator` header. Never the rest of
/// the User-Agent (OS, terminal, host details). `None` when neither is
/// sent, or the token is longer than [`MAX_CLIENT_PRODUCT_LEN`] or holds
/// anything but ASCII letters, digits and `._+-/` (no log injection, no
/// free text).
pub(crate) fn client_product(header: impl Fn(&str) -> Option<String>) -> Option<String> {
    let token = |v: String| {
        let t = v.split_whitespace().next()?;
        (t.len() <= MAX_CLIENT_PRODUCT_LEN
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b)))
        .then(|| t.to_string())
    };
    header("user-agent")
        .and_then(token)
        .or_else(|| header("originator").and_then(token))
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
    let product = client_product(lookup);
    crate::images::handle_images(&s, value, caller, private, error_caller, product).await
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

#[cfg(test)]
mod tests {
    use super::client_product;

    fn product(headers: &[(&str, &str)]) -> Option<String> {
        client_product(|name: &str| {
            headers
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn keeps_only_the_user_agent_product_token() {
        let ua =
            "codex_cli_rs/0.179.0 (Mac OS 15.1.1; arm64) iTerm.app/3.5.10 (codex_exec; 0.179.0)";
        assert_eq!(
            product(&[("user-agent", ua), ("originator", "codex_exec")]).as_deref(),
            Some("codex_cli_rs/0.179.0")
        );
        assert_eq!(
            product(&[("user-agent", "claude-cli/2.1.3 (external, cli)")]).as_deref(),
            Some("claude-cli/2.1.3")
        );
    }

    #[test]
    fn falls_back_to_the_originator() {
        assert_eq!(
            product(&[("originator", "codex_cli_rs")]).as_deref(),
            Some("codex_cli_rs")
        );
        // An unusable User-Agent token does not hide a usable originator.
        assert_eq!(
            product(&[("user-agent", "x=1;y"), ("originator", "my_app")]).as_deref(),
            Some("my_app")
        );
    }

    #[test]
    fn drops_free_text_and_overlong_tokens() {
        assert_eq!(product(&[]), None);
        assert_eq!(product(&[("user-agent", "   ")]), None);
        assert_eq!(product(&[("user-agent", "a\"b=c")]), None);
        assert_eq!(product(&[("user-agent", "Mozilla/5.0\u{1b}[31m")]), None);
        let long = format!("{}/1.0", "x".repeat(64));
        assert_eq!(product(&[("user-agent", &long)]), None);
        let max = "y".repeat(64);
        assert_eq!(
            product(&[("user-agent", &max)]).as_deref(),
            Some(max.as_str())
        );
    }
}
