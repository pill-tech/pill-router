#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use tower::ServiceExt;

use pill_router::app::{Services, bootstrap_with, build_router};
use pill_router_core::credentials::OAuthCredential;
use pill_router_core::netguard::{HostLookup, LookupFuture};
use pill_router_core::{ConfigStore, MasterKey, OutboundClient, RouterConfig, system_clock};

pub const PROVIDER_SECRET: &str = "sk-mock-provider-secret-0123456789";
pub const OAUTH_ACCESS: &str = "oauth-access-secret-abcdef123456";
pub const OAUTH_REFRESH: &str = "oauth-refresh-secret-zyxwvu987654";

pub struct Harness {
    pub services: Services,
    pub app: Router,
    pub _dir: tempfile::TempDir,
}

/// Spawn a mock OpenAI-compatible upstream that answers chat completions.
pub async fn mock_openai_upstream() -> SocketAddr {
    use axum::routing::post;
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if auth != format!("Bearer {PROVIDER_SECRET}") {
                return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error": {"message": "bad key"}})));
            }
            (
                StatusCode::OK,
                axum::Json(json!({
                    "id": "chatcmpl-1",
                    "object": "chat.completion",
                    "model": body["model"],
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "pong"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15,
                              "prompt_tokens_details": {"cached_tokens": 4}}
                })),
            )
        }),
    )
    .layer(axum::extract::DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Mock Anthropic OAuth endpoints (token, usage, profile) for sign-in and
/// plan polling. `tier` is the profile's rate-limit tier; `None` makes the
/// profile endpoint fail.
pub async fn mock_anthropic(tier: Arc<Mutex<Option<String>>>) -> String {
    let app = axum::Router::new()
        .route(
            "/oauth/token",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "access_token": "at-signin-test",
                    "refresh_token": "rt-signin-test",
                    "expires_in": 3600
                }))
            }),
        )
        .route(
            "/api/oauth/usage",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "five_hour": {"utilization": 5, "resets_at": "2030-01-01T05:00:00Z"},
                    "seven_day": {"utilization": 20, "resets_at": "2030-01-07T00:00:00Z"}
                }))
            }),
        )
        .route(
            "/api/oauth/profile",
            axum::routing::get(move || {
                let tier = tier.lock().clone();
                async move {
                    match tier {
                        Some(t) => (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"organization": {"rate_limit_tier": t}})),
                        ),
                        None => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"error": "unavailable"})),
                        ),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Point the Claude Code sign-in and plan polling at a fresh
/// [`mock_anthropic`]; returns its profile tier switch.
pub async fn with_mock(h: &Harness) -> Arc<Mutex<Option<String>>> {
    let tier = Arc::new(Mutex::new(Some("default_claude_max_5x".to_string())));
    let base = mock_anthropic(tier.clone()).await;
    h.services
        .config
        .update(|c| {
            c.pollers.anthropic_base_url = base.clone();
            c.signin.claude_code = Some(pill_router_core::config::SigninProviderConfig {
                token_url: Some(format!("{base}/oauth/token")),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    tier
}

/// Answers every name with the same addresses; none: the lookup fails.
#[derive(Default)]
pub struct Names(pub Mutex<Vec<std::net::IpAddr>>);

impl Names {
    pub fn set(&self, ips: &[&str]) {
        *self.0.lock() = ips.iter().map(|ip| ip.parse().unwrap()).collect();
    }
}

impl HostLookup for Names {
    fn lookup(&self, _: &str) -> LookupFuture {
        let ips = self.0.lock().clone();
        Box::pin(async move {
            if ips.is_empty() {
                return Err(std::io::Error::other("no such host"));
            }
            Ok(ips)
        })
    }
}

pub async fn harness() -> Harness {
    harness_with(Arc::new(Names::default())).await
}

/// [`harness`], with host names looked up in `names`.
pub async fn harness_with(names: Arc<Names>) -> Harness {
    let upstream = mock_openai_upstream().await;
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
id = "cc-1"
provider = "claude_code"
label = "primary"
plan_tier = "max_20x"

[[accounts]]
id = "ag-1"
provider = "antigravity"
label = "family"

[[api_providers]]
id = "mock"
name = "Mock"
dialect = "openai_chat"
base_url = "http://{upstream}/v1"
api_keys = ["{secret}"]
headers = {{ "x-trace" = "on", "x-auth-extra" = "hidden-header-secret" }}
[api_providers.pricing]
input_per_mtok = 1.0
output_per_mtok = 2.0

[[models]]
model = "gpt-test"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["mock"] }}

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["mock"] }}
"#,
        data = dir.path().join("data").display().to_string(),
        upstream = upstream,
        secret = PROVIDER_SECRET,
    );
    let path = dir.path().join("pill-router.toml");
    std::fs::write(&path, &text).unwrap();
    let cfg = RouterConfig::load(&path).unwrap();
    let store = ConfigStore::new(cfg, Some(path)).unwrap();
    let services = bootstrap_with(
        store,
        system_clock(),
        Some(MasterKey::generate()),
        OutboundClient::with_lookup(std::time::Duration::from_secs(10), names),
    )
    .unwrap();

    // A sealed OAuth credential that must never leak through any surface.
    let cred = OAuthCredential {
        access_token: OAUTH_ACCESS.into(),
        refresh_token: Some(OAUTH_REFRESH.into()),
        ..Default::default()
    };
    services
        .db
        .set_account_credential(&services.vault, "cc-1", &cred.to_secret(), None)
        .unwrap();

    let app = build_router(&services);
    Harness {
        services,
        app,
        _dir: dir,
    }
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Value,
    pub text: String,
}

pub async fn send(app: &Router, req: Request<Body>) -> Resp {
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    let headers = r.headers().clone();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp {
        status,
        headers,
        body,
        text,
    }
}

pub fn json_req(method: &str, uri: &str, body: Value, extra: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

pub fn get(uri: &str, extra: &[(&str, &str)]) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri(uri);
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap()
}

pub async fn mcp(app: &Router, method: &str, params: Value, auth: Option<&str>) -> Resp {
    let bearer = auth.map(|t| format!("Bearer {t}"));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(b) = bearer.as_deref() {
        headers.push(("authorization", b));
    }
    send(
        app,
        json_req(
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            &headers,
        ),
    )
    .await
}

pub fn assert_no_secrets(s: &str) {
    for secret in [
        PROVIDER_SECRET,
        OAUTH_ACCESS,
        OAUTH_REFRESH,
        "hidden-header-secret",
    ] {
        assert!(!s.contains(secret), "secret leaked: {secret} in {s}");
    }
}

/// Path of the workspace's mock ACP harness binary. Cargo puts binaries in
/// the profile artifact dir (`target/<profile>/`), which is an ancestor of
/// this test executable in both the classic and the split build-dir layouts.
/// Built on demand when this test binary runs without the rest of the workspace.
pub fn mock_bin() -> String {
    use std::sync::OnceLock;
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| acp_bin("mock-acp-harness")).clone()
}

/// [`mock_bin`] for the stand-in for the Grok CLI.
pub fn mock_grok_bin() -> String {
    use std::sync::OnceLock;
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| acp_bin("mock-grok")).clone()
}

fn acp_bin(bin: &str) -> String {
    use std::path::PathBuf;
    let name = format!("{bin}{}", std::env::consts::EXE_SUFFIX);
    let find = || {
        let exe = std::env::current_exe().unwrap();
        let mut roots: Vec<PathBuf> = exe.ancestors().map(PathBuf::from).collect();
        if let Ok(t) = std::env::var("CARGO_TARGET_DIR") {
            roots.push(PathBuf::from(t).join("debug"));
        }
        roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug"));
        roots
            .into_iter()
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
    };
    if let Some(p) = find() {
        return p.display().to_string();
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = std::process::Command::new(cargo)
        .args(["build", "-p", "pill-router-acp", "--bin", bin])
        .status()
        .expect("build a mock harness");
    assert!(status.success(), "building {bin} failed");
    find()
        .unwrap_or_else(|| panic!("{bin} not found after building it"))
        .display()
        .to_string()
}
