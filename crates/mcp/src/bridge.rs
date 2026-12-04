//! `pill-router mcp-stdio --url <router-url>`: newline-delimited JSON-RPC on
//! stdio, forwarded to a running router's hosted `/mcp` endpoint.

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::protocol::{INTERNAL_ERROR, PARSE_ERROR, RpcResponse};

/// Upper bound for one forwarded MCP call (tools such as health checks poll upstreams).
pub const BRIDGE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

pub struct StdioBridge {
    endpoint: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl StdioBridge {
    /// `base_url` is the router root (e.g. `http://127.0.0.1:8317`) or the full `/mcp` URL.
    pub fn new(base_url: &str, token: Option<String>) -> Self {
        let trimmed = base_url.trim_end_matches('/');
        let endpoint = if trimmed.ends_with("/mcp") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/mcp")
        };
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(BRIDGE_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            endpoint,
            token,
            client,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    async fn forward(&self, line: &str, session: &mut Option<String>) -> Option<String> {
        let parsed = serde_json::from_str::<Value>(line).ok();
        // A notification (object without `id`) must never get a reply, even on errors.
        let notification = parsed
            .as_ref()
            .is_some_and(|v| v.is_object() && v.get("id").is_none());
        let id = parsed
            .as_ref()
            .and_then(|v| v.get("id").cloned())
            .unwrap_or(Value::Null);
        let reply = self.forward_inner(line, id, session).await;
        if notification { None } else { reply }
    }

    async fn forward_inner(
        &self,
        line: &str,
        id: Value,
        session: &mut Option<String>,
    ) -> Option<String> {
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(line.to_string());
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        if let Some(s) = session.as_deref() {
            req = req.header("mcp-session-id", s);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                return Some(error_line(
                    id,
                    INTERNAL_ERROR,
                    &format!("router unreachable: {e}"),
                ));
            }
        };
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *session = Some(sid.to_string());
        }
        let status = resp.status();
        if status == reqwest::StatusCode::ACCEPTED {
            return None;
        }
        let body = resp.text().await.unwrap_or_default();
        if body.trim().is_empty() {
            return None;
        }
        if !status.is_success()
            && serde_json::from_str::<Value>(&body).map_or(true, |v| v.get("jsonrpc").is_none())
        {
            return Some(error_line(
                id,
                INTERNAL_ERROR,
                &format!("router returned HTTP {status}"),
            ));
        }
        Some(body.trim().to_string())
    }

    /// Pump messages until stdin closes.
    pub async fn run<R, W>(&self, reader: R, mut writer: W) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut session = None;
        while let Some(line) = lines.next_line().await? {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if serde_json::from_str::<Value>(line).is_err() {
                let out = error_line(Value::Null, PARSE_ERROR, "invalid JSON");
                writer.write_all(out.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
                continue;
            }
            if let Some(out) = self.forward(line, &mut session).await {
                writer.write_all(out.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
            }
        }
        Ok(())
    }
}

fn error_line(id: Value, code: i64, msg: &str) -> String {
    serde_json::to_string(&RpcResponse::err(id, code, msg)).unwrap_or_default()
}
