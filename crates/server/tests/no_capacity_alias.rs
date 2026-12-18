//! A key restricted to a model alias that runs out of capacity is told so in
//! terms of the alias it asked for: the data plane never names the canonical
//! route behind it. Operator surfaces (route test, error log) keep it.

mod common;

use axum::http::StatusCode;
use common::{json_req, send};
use serde_json::{Value, json};

use pill_router::app::{Services, bootstrap, build_router};
use pill_router_core::config::ApiAuthMode;
use pill_router_core::storage::NewApiKey;
use pill_router_core::{ConfigStore, MasterKey, RouterConfig, system_clock};

const CANON_CHAT: &str = "canonical-chat-sentinel";
const CANON_IMG: &str = "canonical-img-sentinel";
const ALIAS_CHAT: &str = "public-chat-alias";
const ALIAS_IMG: &str = "public-img-alias";
const SEARCH: &str = "/v1/alpha/search";

struct H {
    s: Services,
    app: axum::Router,
    _dir: tempfile::TempDir,
}

/// Both routes are aliased and have no eligible target: the only account
/// and the only API provider are disabled.
async fn harness() -> H {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        r#"
[server]
data_dir = {data:?}

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"
antigravity_quota_base_url = "http://127.0.0.1:9"

[[accounts]]
id = "cc-off"
provider = "claude_code"
enabled = false

[[api_providers]]
id = "prov-off"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
enabled = false

[[models]]
model = "{CANON_CHAT}"
aliases = ["{ALIAS_CHAT}"]
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["cc-off"] }}
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["prov-off"] }}

[[models]]
model = "{CANON_IMG}"
aliases = ["{ALIAS_IMG}"]
image_generation = true
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["prov-off"] }}
"#,
        data = dir.path().join("data").display().to_string(),
    );
    let path = dir.path().join("pill-router.toml");
    std::fs::write(&path, &text).unwrap();
    let cfg = RouterConfig::load(&path).unwrap();
    let store = ConfigStore::new(cfg, Some(path)).unwrap();
    let s = bootstrap(store, system_clock(), Some(MasterKey::generate())).unwrap();
    s.config
        .update(|c| {
            c.auth.api = ApiAuthMode::ApiKeys;
            Ok(())
        })
        .unwrap();
    let app = build_router(&s);
    H { s, app, _dir: dir }
}

impl H {
    /// A key allowed `models` (empty: every model).
    fn key(&self, models: &[&str]) -> String {
        let (_, key) = self
            .s
            .db
            .create_api_key(&NewApiKey {
                name: "k".into(),
                allowed_models: models.iter().map(|m| m.to_string()).collect(),
                ..Default::default()
            })
            .unwrap();
        format!("Bearer {}", key.expose())
    }
}

/// Every data-plane POST endpoint with a minimal body for `model`.
fn requests(chat: &str, img: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "/v1/chat/completions",
            json!({"model": chat, "messages": [{"role": "user", "content": "hi"}]}),
        ),
        ("/v1/responses", json!({"model": chat, "input": "hi"})),
        (
            "/v1/responses/compact",
            json!({"model": chat, "input": [{"role": "user", "content": "hi"}]}),
        ),
        (
            SEARCH,
            json!({"id": "s", "model": chat,
                   "commands": {"search_query": [{"q": "hi"}]}}),
        ),
        (
            "/v1/messages",
            json!({"model": chat, "max_tokens": 16,
                   "messages": [{"role": "user", "content": "hi"}]}),
        ),
        (
            "/v1/images/generations",
            json!({"model": img, "prompt": "a lighthouse"}),
        ),
    ]
}

#[tokio::test]
async fn alias_only_key_no_capacity_never_names_the_canonical_route() {
    let h = harness().await;
    let key = h.key(&[ALIAS_CHAT, ALIAS_IMG]);
    for (path, body) in requests(ALIAS_CHAT, ALIAS_IMG) {
        let alias = body["model"].as_str().unwrap().to_string();
        let r = send(
            &h.app,
            json_req("POST", path, body, &[("authorization", key.as_str())]),
        )
        .await;
        // Web search: nothing on the route could ever serve it (a disabled
        // Claude Code account and a disabled Chat provider), so a 400.
        let (status, wording) = if path == SEARCH {
            (
                StatusCode::BAD_REQUEST,
                format!("web search is not supported for model `{alias}`"),
            )
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("no capacity for `{alias}`: every tier is exhausted or ineligible"),
            )
        };
        assert_eq!(r.status, status, "{path}: {}", r.text);
        assert!(r.text.contains(&wording), "{path}: {}", r.text);
        for canon in [CANON_CHAT, CANON_IMG] {
            assert!(
                !r.text.contains(canon),
                "{path} leaked `{canon}`: {}",
                r.text
            );
        }
        for (name, value) in &r.headers {
            let v = value.to_str().unwrap_or_default();
            for canon in [CANON_CHAT, CANON_IMG] {
                assert!(!v.contains(canon), "{path} header {name} leaked `{canon}`");
            }
        }
    }
    // The canonical names stay off-limits to this key.
    for (path, body) in requests(CANON_CHAT, CANON_IMG) {
        let r = send(
            &h.app,
            json_req("POST", path, body, &[("authorization", key.as_str())]),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: {}", r.text);
    }

    // The operator error log keeps the resolved route name.
    let errors = h.s.db.recent_errors(1000).unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.kind == "no_capacity" && e.message.contains(CANON_CHAT)),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.kind == "search_unsupported" && e.model.as_deref() == Some(CANON_CHAT)),
        "{errors:?}"
    );
}

#[tokio::test]
async fn canonical_requests_keep_the_exact_no_capacity_wording() {
    let h = harness().await;
    let key = h.key(&[]);
    for (path, body) in requests(CANON_CHAT, CANON_IMG) {
        let canon = body["model"].as_str().unwrap().to_string();
        let r = send(
            &h.app,
            json_req("POST", path, body, &[("authorization", key.as_str())]),
        )
        .await;
        let (status, wording) = if path == SEARCH {
            (
                StatusCode::BAD_REQUEST,
                format!("web search is not supported for model `{canon}`"),
            )
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("no capacity for `{canon}`: every tier is exhausted or ineligible"),
            )
        };
        assert_eq!(r.status, status, "{path}: {}", r.text);
        assert!(r.text.contains(&wording), "{path}: {}", r.text);
    }
}

#[tokio::test]
async fn operator_route_reports_keep_the_canonical_route_name() {
    let h = harness().await;
    for (alias, canon) in [(ALIAS_CHAT, CANON_CHAT), (ALIAS_IMG, CANON_IMG)] {
        let expected = format!("no capacity for `{canon}`: every tier is exhausted or ineligible");
        // `/api/route/test` (portal and MCP route test).
        let r = send(
            &h.app,
            json_req("POST", "/api/route/test", json!({"model": alias}), &[]),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        assert_eq!(r.body["ok"], false, "{}", r.text);
        assert_eq!(r.body["error"], expected.as_str(), "{}", r.text);
        // The model listing's summary.
        let cfg = h.s.config.current();
        let report = pill_router_proxy::route_test_summary(&h.s.proxy, &cfg, alias);
        assert!(!report.ok);
        assert_eq!(report.error.as_deref(), Some(expected.as_str()));
    }
}
