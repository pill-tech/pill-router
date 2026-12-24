//! Hosted Streamable HTTP MCP endpoint (`POST /mcp`).

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use std::sync::Arc;

use pill_router_core::storage::McpScope;

use crate::control::{ControlError, ControlPlane};
use crate::protocol::{
    FORBIDDEN, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
    RpcRequest, RpcResponse, negotiate_version, tool_result,
};
use crate::redact::redact;
use crate::tools::{self, TOOLS};

/// Caller scope inserted by the server's MCP auth gate. When it is missing the
/// MCP server fails closed and treats the caller as read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpCaller {
    pub scope: McpScope,
}

#[derive(Clone)]
pub struct McpServer {
    control: Arc<ControlPlane>,
}

/// Most messages one JSON-RPC batch may hold; a longer batch is refused whole.
pub const MAX_BATCH: usize = 16;

const INSTRUCTIONS: &str = "pill-router control plane. Start with quotas_summary for runway, \
accounts_list for sign-in health, resets_plan for banked resets, and route_test to see how a model routes.";

impl McpServer {
    pub fn new(control: Arc<ControlPlane>) -> Self {
        Self { control }
    }

    pub fn router(self) -> axum::Router {
        axum::Router::new()
            .route(
                "/mcp",
                post(handle_post).get(handle_get).delete(handle_delete),
            )
            .with_state(self)
    }

    /// Handle one JSON-RPC message. Returns `None` for notifications.
    pub async fn handle(&self, scope: McpScope, req: RpcRequest) -> Option<RpcResponse> {
        // Notifications (no `id`) never get a response, even when invalid.
        let id = req.id.clone()?;
        if req.jsonrpc != "2.0" {
            return Some(RpcResponse::err(
                id,
                INVALID_REQUEST,
                "jsonrpc must be \"2.0\"",
            ));
        }
        let params = req.params.clone().unwrap_or(Value::Null);
        let resp = match req.method.as_str() {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                RpcResponse::ok(
                    id,
                    json!({
                        "protocolVersion": negotiate_version(requested),
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "pill-router", "version": env!("CARGO_PKG_VERSION")},
                        "instructions": INSTRUCTIONS,
                    }),
                )
            }
            "ping" => RpcResponse::ok(id, json!({})),
            "tools/list" => {
                let tools: Vec<Value> = TOOLS
                    .iter()
                    .filter(|t| scope == McpScope::Admin || !t.admin)
                    .map(|t| t.to_json())
                    .collect();
                RpcResponse::ok(id, json!({"tools": tools}))
            }
            "tools/call" => self.call(id, scope, &params).await,
            other => RpcResponse::err(id, METHOD_NOT_FOUND, format!("method not found: {other}")),
        };
        Some(resp)
    }

    async fn call(&self, id: Value, scope: McpScope, params: &Value) -> RpcResponse {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return RpcResponse::err(id, INVALID_PARAMS, "tools/call requires `name`");
        };
        let Some(def) = tools::find(name) else {
            return RpcResponse::err(id, INVALID_PARAMS, format!("unknown tool `{name}`"));
        };
        if def.admin && scope != McpScope::Admin {
            return RpcResponse::err(id, FORBIDDEN, format!("`{name}` requires the admin scope"));
        }
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return RpcResponse::err(id, INVALID_PARAMS, "`arguments` must be an object");
        }
        match self.control.call_tool(name, args).await {
            Ok(mut value) => {
                redact(&mut value);
                RpcResponse::ok(id, tool_result(&value, false))
            }
            Err(ControlError::Internal(msg)) => RpcResponse::err(id, INTERNAL_ERROR, msg),
            Err(e) => {
                // Domain errors are tool errors (visible to the model), not protocol errors.
                let mut v = json!({"error": e.kind(), "message": e.to_string()});
                redact(&mut v);
                RpcResponse::ok(id, tool_result(&v, true))
            }
        }
    }
}

fn caller_scope(caller: Option<Extension<McpCaller>>) -> McpScope {
    caller
        .map(|Extension(c)| c.scope)
        .unwrap_or(McpScope::ReadOnly)
}

async fn handle_post(
    State(server): State<McpServer>,
    caller: Option<Extension<McpCaller>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let scope = caller_scope(caller);
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(RpcResponse::err(
                    Value::Null,
                    PARSE_ERROR,
                    format!("parse error: {e}"),
                )),
            )
                .into_response();
        }
    };
    let session = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut is_initialize = false;
    let response_body: Option<Value> = match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                Some(
                    serde_json::to_value(RpcResponse::err(
                        Value::Null,
                        INVALID_REQUEST,
                        "empty batch",
                    ))
                    .unwrap_or_default(),
                )
            } else if items.len() > MAX_BATCH {
                Some(
                    serde_json::to_value(RpcResponse::err(
                        Value::Null,
                        INVALID_REQUEST,
                        format!("a batch may hold at most {MAX_BATCH} messages"),
                    ))
                    .unwrap_or_default(),
                )
            } else {
                let mut out = Vec::new();
                for item in items {
                    match serde_json::from_value::<RpcRequest>(item) {
                        Ok(req) => {
                            is_initialize |= req.method == "initialize";
                            if let Some(r) = server.handle(scope, req).await {
                                out.push(serde_json::to_value(r).unwrap_or_default());
                            }
                        }
                        Err(e) => out.push(
                            serde_json::to_value(RpcResponse::err(
                                Value::Null,
                                INVALID_REQUEST,
                                e.to_string(),
                            ))
                            .unwrap_or_default(),
                        ),
                    }
                }
                (!out.is_empty()).then_some(Value::Array(out))
            }
        }
        single => match serde_json::from_value::<RpcRequest>(single) {
            Ok(req) => {
                is_initialize = req.method == "initialize";
                server
                    .handle(scope, req)
                    .await
                    .map(|r| serde_json::to_value(r).unwrap_or_default())
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(RpcResponse::err(
                        Value::Null,
                        INVALID_REQUEST,
                        e.to_string(),
                    )),
                )
                    .into_response();
            }
        },
    };

    match response_body {
        None => StatusCode::ACCEPTED.into_response(),
        Some(body) => {
            let mut resp = Json(body).into_response();
            let sid = if is_initialize {
                Some(uuid::Uuid::new_v4().to_string())
            } else {
                session
            };
            if let Some(sid) = sid.and_then(|s| HeaderValue::from_str(&s).ok()) {
                resp.headers_mut().insert("mcp-session-id", sid);
            }
            resp
        }
    }
}

/// No server-initiated stream: every response is delivered inline.
async fn handle_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        "server-initiated streams are not offered",
    )
        .into_response()
}

async fn handle_delete() -> Response {
    StatusCode::NO_CONTENT.into_response()
}
