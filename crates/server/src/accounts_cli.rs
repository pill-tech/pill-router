//! `pill-router accounts list|rename`: account administration against a
//! running router through its hosted `/mcp` endpoint, with the same URL and
//! token as `pill-router mcp-stdio`. Renaming changes the display label only:
//! the account id, credential, grants and routing pools stay as they are.

use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;

/// Default router address, as for `acp-stdio` and `mcp-stdio`.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8317";
/// Shown in place of an unknown plan tier.
pub const NO_PLAN: &str = "-";

/// One-shot client for the router's `/mcp` tools.
pub struct McpClient {
    endpoint: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl McpClient {
    /// `base_url` is the router root (e.g. `http://127.0.0.1:8317`) or the full `/mcp` URL.
    pub fn new(base_url: &str, token: Option<String>) -> anyhow::Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            bail!("--url cannot be empty");
        }
        let endpoint = if trimmed.ends_with("/mcp") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/mcp")
        };
        // Never through an ambient HTTP(S)_PROXY: the request carries an
        // admin bearer token and only ever goes to the router itself.
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            endpoint,
            // A token read from a CRLF env file must not keep its `\r`.
            token: token.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
            client,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Call one MCP tool and return its structured result. Tool errors
    /// (`isError`), JSON-RPC errors and HTTP failures all become `Err`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        });
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("accept", "application/json")
            .json(&body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("could not reach the router at {}", self.endpoint))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            let detail = parsed
                .as_ref()
                .and_then(error_message)
                .unwrap_or_else(|| text.trim().chars().take(200).collect());
            // A 403 here is the router refusing open MCP on a public bind:
            // its message names the fix, and no token changes it.
            let hint = match (status.as_u16(), &self.token) {
                (401, None) => {
                    " (no token sent: pass an MCP token with --token or PILL_ROUTER_MCP_TOKEN)"
                }
                (401, Some(_)) => " (the token was rejected: check it is a current MCP token)",
                _ => "",
            };
            bail!("router answered {status}: {detail}{hint}");
        }
        let v = parsed.ok_or_else(|| anyhow!("router answered with invalid JSON"))?;
        if let Some(e) = v.get("error") {
            if e.get("code").and_then(Value::as_i64) == Some(pill_router_mcp::protocol::FORBIDDEN) {
                bail!("{}", admin_scope_needed(name, self.token.is_some()));
            }
            let msg = e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("{name}: {msg}");
        }
        let result = v
            .get("result")
            .ok_or_else(|| anyhow!("router answered without a result"))?;
        let content = result
            .get("structuredContent")
            .cloned()
            .unwrap_or(Value::Null);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let msg = error_message(&content).unwrap_or_else(|| content.to_string());
            bail!("{msg}");
        }
        Ok(content)
    }
}

/// What to do when `tool` needs the admin scope the caller lacks.
fn admin_scope_needed(tool: &str, token_sent: bool) -> String {
    if token_sent {
        format!("`{tool}` needs an admin MCP token; this one is read-only")
    } else {
        format!(
            "`{tool}` needs the admin scope: with auth.mcp = \"bearer_tokens\" pass an admin token \
             (--token or PILL_ROUTER_MCP_TOKEN); with open MCP and a portal password, set \
             auth.mcp_open_admin = true"
        )
    }
}

/// The human message in an `{"error": {...}}`, `{"error": "...", "message": "..."}`
/// or `{"message": "..."}` body.
fn error_message(v: &Value) -> Option<String> {
    v.get("message")
        .or_else(|| v.get("error").and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn text<'a>(a: &'a Value, key: &str) -> &'a str {
    a.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The plan tier to show: trimmed, or [`NO_PLAN`] when unknown.
pub fn plan_cell(account: &Value) -> &str {
    match text(account, "plan_tier").trim() {
        "" => NO_PLAN,
        p => p,
    }
}

/// A plain table of `accounts_list` output: id, provider, label, plan and status.
pub fn format_accounts_table(list: &Value) -> String {
    let empty = Vec::new();
    let accounts = list
        .get("accounts")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if accounts.is_empty() {
        return "No accounts.\n".into();
    }
    let header = ["ID", "PROVIDER", "LABEL", "PLAN", "STATUS"];
    let rows: Vec<[String; 5]> = accounts
        .iter()
        .map(|a| {
            let mut status = text(a, "status").to_string();
            if a.get("enabled").and_then(Value::as_bool) == Some(false) && status != "disabled" {
                status.push_str(" (disabled)");
            }
            [
                text(a, "id").to_string(),
                text(a, "provider").to_string(),
                text(a, "label").to_string(),
                plan_cell(a).to_string(),
                status,
            ]
        })
        .collect();
    let mut widths = header.map(|h| h.chars().count());
    for r in &rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: [&str; 5]| {
        let mut l = String::new();
        for (i, (c, w)) in cells.iter().zip(widths).enumerate() {
            if i + 1 == cells.len() {
                l.push_str(c);
            } else {
                l.push_str(c);
                l.extend(std::iter::repeat_n(' ', w - c.chars().count() + 2));
            }
        }
        out.push_str(l.trim_end());
        out.push('\n');
    };
    line(header);
    for r in &rows {
        line([&r[0], &r[1], &r[2], &r[3], &r[4]]);
    }
    out
}

/// `pill-router accounts list`: the table (or the router's JSON).
pub async fn list(client: &McpClient, json_out: bool) -> anyhow::Result<String> {
    let v = client.call_tool("accounts_list", json!({})).await?;
    Ok(if json_out {
        format!("{}\n", serde_json::to_string_pretty(&v)?)
    } else {
        format_accounts_table(&v)
    })
}

/// `pill-router accounts rename <id> <label>`: the router validates the label
/// (trimmed, 1-128 characters, no control characters, unique per provider).
pub async fn rename(
    client: &McpClient,
    account_id: &str,
    label: &str,
    json_out: bool,
) -> anyhow::Result<String> {
    let v = client
        .call_tool(
            "account_toggle",
            json!({"account_id": account_id, "label": label}),
        )
        .await?;
    Ok(if json_out {
        format!("{}\n", serde_json::to_string_pretty(&v)?)
    } else {
        format!("Renamed {} to \"{}\".\n", text(&v, "id"), text(&v, "label"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_accepts_root_or_mcp_url() {
        let c = McpClient::new("http://127.0.0.1:8317/", None).unwrap();
        assert_eq!(c.endpoint(), "http://127.0.0.1:8317/mcp");
        let c = McpClient::new("https://pill-router.tail/mcp", Some(" ".into())).unwrap();
        assert_eq!(c.endpoint(), "https://pill-router.tail/mcp");
        assert!(c.token.is_none());
        // A CRLF env file leaves `\r\n` on the value.
        let c = McpClient::new("http://127.0.0.1:8317", Some(" prm-abc\r\n".into())).unwrap();
        assert_eq!(c.token.as_deref(), Some("prm-abc"));
        assert!(McpClient::new("  ", None).is_err());
    }

    #[test]
    fn table_shows_a_dash_for_unknown_plans_and_flags_disabled_rows() {
        let list = json!({"accounts": [
            {"id": "cc-1", "provider": "claude_code", "label": "Work", "plan_tier": "max_20x", "status": "active", "enabled": true},
            {"id": "codex-long-id", "provider": "codex", "label": "Ünïcode", "plan_tier": "  ", "status": "needs_signin", "enabled": false},
            {"id": "ag-1", "provider": "antigravity", "label": "family", "status": "disabled", "enabled": false},
        ]});
        let t = format_accounts_table(&list);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 4, "{t}");
        assert!(lines[0].starts_with("ID "), "{t}");
        assert!(lines[1].contains("max_20x"), "{t}");
        assert!(lines[2].contains(" - "), "{t}");
        assert!(lines[2].ends_with("needs_signin (disabled)"), "{t}");
        assert!(
            lines[3].ends_with("disabled") && !lines[3].contains("(disabled)"),
            "{t}"
        );
        // Columns line up, counting characters rather than bytes.
        let col = |l: &str, needle: &str| {
            l.chars().count() - l[l.find(needle).unwrap()..].chars().count()
        };
        assert_eq!(col(lines[0], "PLAN"), col(lines[1], "max_20x"));
        assert_eq!(col(lines[0], "PLAN"), col(lines[2], "- "));
        assert_eq!(
            format_accounts_table(&json!({"accounts": []})),
            "No accounts.\n"
        );
    }

    #[test]
    fn error_messages_are_read_from_every_shape() {
        assert_eq!(
            error_message(&json!({"error": "conflict", "message": "taken"})).as_deref(),
            Some("taken")
        );
        assert_eq!(
            error_message(&json!({"error": {"type": "x", "message": "nested"}})).as_deref(),
            Some("nested")
        );
        assert_eq!(error_message(&json!({"error": "bare"})), None);
    }
}
