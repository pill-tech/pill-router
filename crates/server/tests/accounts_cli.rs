//! `pill-router accounts list|rename` against a live router over `/mcp`.

mod common;

use common::*;
use pill_router::accounts_cli::{self, McpClient};
use pill_router_core::config::McpAuthMode;
use pill_router_core::storage::McpScope;

async fn serve(h: &Harness) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn list_shows_plan_tiers_and_rename_round_trips() {
    let h = harness().await;
    let url = serve(&h).await;
    let c = McpClient::new(&url, None).unwrap();

    let table = accounts_cli::list(&c, false).await.unwrap();
    let row = |t: &str, id: &str| {
        t.lines()
            .find(|l| l.starts_with(&format!("{id} ")))
            .unwrap_or_else(|| panic!("{id} missing:\n{t}"))
            .to_string()
    };
    assert!(table.starts_with("ID "), "{table}");
    let cc = row(&table, "cc-1");
    assert!(cc.contains("claude_code") && cc.contains("primary") && cc.contains("max_20x"));
    // ag-1 has no plan yet: a dash, never a blank cell.
    let ag = row(&table, "ag-1");
    assert!(ag.contains(" - "), "{ag}");
    assert_no_secrets(&table);

    let out = accounts_cli::rename(&c, "cc-1", "  Work Claude ", false)
        .await
        .unwrap();
    assert_eq!(out, "Renamed cc-1 to \"Work Claude\".\n");
    assert_eq!(
        h.services.config.current().account("cc-1").unwrap().label,
        "Work Claude"
    );
    let json_list = accounts_cli::list(&c, true).await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&json_list).unwrap();
    assert!(
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "cc-1"
                && a["label"] == "Work Claude"
                && a["plan_tier"] == "max_20x")
    );
    assert_no_secrets(&json_list);
}

#[tokio::test]
async fn rename_errors_reach_the_cli() {
    let h = harness().await;
    let url = serve(&h).await;
    let c = McpClient::new(&format!("{url}/mcp"), None).unwrap();

    let e = accounts_cli::rename(&c, "nope", "Ghost", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("not found"), "{e}");
    let e = accounts_cli::rename(&c, "cc-1", "   ", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("empty"), "{e}");
    assert_eq!(
        h.services.config.current().account("cc-1").unwrap().label,
        "primary"
    );

    // A second Claude account already called "primary" (any case).
    let a: pill_router_core::AccountConfig = serde_json::from_value(
        serde_json::json!({"id": "cc-2", "provider": "claude_code", "label": "Spare"}),
    )
    .unwrap();
    h.services
        .config
        .update(|c| {
            c.accounts.push(a);
            Ok(())
        })
        .unwrap();
    let e = accounts_cli::rename(&c, "cc-2", "PRIMARY", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("already used") && e.contains("cc-1"), "{e}");
    assert_eq!(
        h.services.config.current().account("cc-2").unwrap().label,
        "Spare"
    );

    // Nothing listening.
    let dead = McpClient::new("http://127.0.0.1:9", None).unwrap();
    let e = accounts_cli::list(&dead, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("could not reach"), "{e}");
}

#[tokio::test]
async fn bearer_tokens_gate_the_cli_by_scope() {
    let h = harness().await;
    let (_, ro) = h
        .services
        .db
        .create_mcp_token("reader", McpScope::ReadOnly, None)
        .unwrap();
    let (_, admin) = h
        .services
        .db
        .create_mcp_token("operator", McpScope::Admin, None)
        .unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.mcp = McpAuthMode::BearerTokens;
            Ok(())
        })
        .unwrap();
    let url = serve(&h).await;

    let e = accounts_cli::list(&McpClient::new(&url, None).unwrap(), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("401") && e.contains("no token sent") && e.contains("--token"),
        "{e}"
    );
    // A token that was sent and refused says so, without the "pass a token" hint.
    let bad = McpClient::new(&url, Some("prm-wrong\r\n".into())).unwrap();
    let e = accounts_cli::list(&bad, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("401") && e.contains("rejected"), "{e}");
    assert!(!e.contains("no token sent"), "{e}");

    let reader = McpClient::new(&url, Some(ro.expose().to_string())).unwrap();
    assert!(accounts_cli::list(&reader, false).await.is_ok());
    let e = accounts_cli::rename(&reader, "cc-1", "Nope", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("admin MCP token") && e.contains("read-only"),
        "{e}"
    );
    assert_eq!(
        h.services.config.current().account("cc-1").unwrap().label,
        "primary"
    );

    // A CRLF env file leaves "\r\n" on the token: it still works.
    let operator = McpClient::new(&url, Some(format!("{}\r\n", admin.expose()))).unwrap();
    let out = accounts_cli::rename(&operator, "cc-1", "Ops", true)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["label"], "Ops");
    assert_eq!(v["id"], "cc-1");
}

#[tokio::test]
async fn open_read_only_mcp_names_the_admin_fix() {
    let h = harness().await;
    h.services
        .config
        .update(|c| {
            c.auth.portal = pill_router_core::config::PortalAuthMode::Password;
            Ok(())
        })
        .unwrap();
    let url = serve(&h).await;
    let c = McpClient::new(&url, None).unwrap();
    assert!(accounts_cli::list(&c, false).await.is_ok());
    let e = accounts_cli::rename(&c, "cc-1", "Nope", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("admin scope") && e.contains("bearer_tokens") && e.contains("mcp_open_admin"),
        "{e}"
    );
}
