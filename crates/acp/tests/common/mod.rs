#![allow(dead_code)]

use pill_router_acp::harness::account_home;
use pill_router_acp::{
    AcpRouter, ClientQueue, ClientSink, HarnessManager, Message, RequestId, RpcError,
};
use pill_router_core::OutboundClient;
use pill_router_core::config::HarnessBinary;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{
    ConfigStore, Database, MasterKey, OAuthCredential, RouterConfig, SubscriptionProvider, Vault,
    system_clock,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub fn mock_bin() -> String {
    env!("CARGO_BIN_EXE_mock-acp-harness").to_string()
}

pub struct Env {
    pub dir: tempfile::TempDir,
    pub config: ConfigStore,
    pub pool: Arc<ModelPoolRouter>,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub harness: Arc<HarnessManager>,
    pub router: Arc<AcpRouter>,
}

impl Env {
    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    pub fn home(&self, provider: SubscriptionProvider, id: &str) -> PathBuf {
        account_home(self.dir.path(), provider, id)
    }

    pub fn set_mode(&self, id: &str, mode: &str) {
        let home = self.home(SubscriptionProvider::ClaudeCode, id);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("mock-mode"), mode).unwrap();
    }

    pub fn store_credential(&self, id: &str, provider: SubscriptionProvider, token: &str) {
        self.db.upsert_account(id, provider, id, "active").unwrap();
        let cred = OAuthCredential {
            access_token: token.into(),
            refresh_token: Some("refresh-value".into()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            account_ref: Some("acct-ref-1".into()),
            ..Default::default()
        };
        self.db
            .set_account_credential(&self.vault, id, &cred.to_secret(), cred.expires_at)
            .unwrap();
    }
}

/// Two Claude Code accounts (`a1`, `a2`) behind `claude-opus-5-5`, served by the mock harness.
pub fn base_config(strategy: &str) -> RouterConfig {
    let mut cfg = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "a1"
        provider = "claude_code"
        [[accounts]]
        id = "a2"
        provider = "claude_code"

        [[models]]
        model = "claude-opus-5-5"
        [[models.tiers]]
        strategy = "{strategy}"
        target = {{ kind = "subscription_pool", provider = "claude_code", accounts = ["a1", "a2"] }}
        "#
    ))
    .unwrap();
    for p in [SubscriptionProvider::ClaudeCode, SubscriptionProvider::Muse] {
        cfg.harness.binaries.insert(
            p,
            HarnessBinary {
                path: mock_bin(),
                args: vec![],
            },
        );
    }
    cfg
}

/// A local URL nothing listens on.
pub const CLOSED_PORT_URL: &str = "http://127.0.0.1:9";

pub fn env_with(mut cfg: RouterConfig) -> Env {
    // Tests never reach Google: unless a test points it at a mock, the
    // Antigravity quota summary goes to a closed local port (and the poller
    // falls back to its ACP probe).
    if cfg.pollers.antigravity_quota_base_url.is_none() {
        cfg.pollers.antigravity_quota_base_url = Some(CLOSED_PORT_URL.into());
    }
    let dir = tempfile::tempdir().unwrap();
    let config = ConfigStore::new(cfg, None).unwrap();
    let pool = Arc::new(ModelPoolRouter::new(system_clock()));
    let db = Database::open_in_memory().unwrap();
    let vault = Arc::new(Vault::new(MasterKey::generate()));
    let harness = Arc::new(HarnessManager::new(
        config.clone(),
        db.clone(),
        vault.clone(),
        dir.path(),
    ));
    let router = AcpRouter::new(config.clone(), pool.clone(), db.clone(), harness.clone());
    Env {
        dir,
        config,
        pool,
        db,
        vault,
        harness,
        router,
    }
}

pub fn env(strategy: &str) -> Env {
    env_with(base_config(strategy))
}

/// In-process ACP client bound to a router.
pub struct Client {
    pub router: Arc<AcpRouter>,
    pub tx: ClientSink,
    pub rx: ClientQueue,
    /// One connection for every call (what it declared at `initialize`
    /// holds for its later calls).
    pub ctx: pill_router_acp::ConnCtx,
    next: i64,
}

impl Client {
    pub fn new(router: Arc<AcpRouter>) -> Self {
        let (tx, rx) = router.client_channel();
        Self {
            router,
            tx,
            rx,
            ctx: pill_router_acp::ConnCtx::local(),
            next: 1,
        }
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let msg = Message::request(RequestId::Num(self.next), method, params);
        match self
            .router
            .handle_with(msg, Some(&self.tx), &self.ctx)
            .await
        {
            Some(Message::Response { result, .. }) => result,
            other => panic!("expected a response, got {other:?}"),
        }
    }

    pub async fn new_session(&mut self) -> (String, Value) {
        let r = self
            .call("session/new", json!({"cwd": "/tmp", "mcpServers": []}))
            .await
            .expect("session/new");
        (r["sessionId"].as_str().unwrap().to_string(), r)
    }

    pub async fn prompt(&mut self, sid: &str, text: &str) -> Result<Value, RpcError> {
        self.call(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
        )
        .await
    }

    pub fn drain(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Some(v) = self.rx.try_recv() {
            out.push(v);
        }
        out
    }
}

/// Text of every `agent_message_chunk` in a list of notifications.
pub fn chunk_texts(msgs: &[Value]) -> Vec<String> {
    msgs.iter()
        .filter(|m| m["method"] == "session/update")
        .filter_map(|m| {
            m.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .collect()
}

/// Serve an axum router on an ephemeral loopback port; returns `http://127.0.0.1:<port>`.
pub async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// The ACP probe timeout of tests that hold probes at `session/new`: past
/// any wait of theirs ([`wait_until`] gives up after 60 s, the mock's
/// `--mock-ag-hold` after 120 s), so a held probe ends only when the test
/// releases it, never on the production timeout (45 s from spawn) however
/// slow its start.
pub const HELD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// The poller loop the server builds (the standard pollers), its
/// Antigravity poller with [`HELD_PROBE_TIMEOUT`].
pub fn held_probe_poll_loop(e: &Env) -> pill_router_acp::PollerLoop {
    use pill_router_acp::{AntigravityPoller, PollerLoop, QuotaPoller};
    let mut pollers = PollerLoop::default_pollers(
        &e.config,
        &e.data_dir(),
        OutboundClient::new(Duration::from_secs(10)),
        &e.db,
        &e.vault,
    );
    let ag = AntigravityPoller::new(e.config.clone(), e.data_dir())
        .with_token_renewal(
            e.db.clone(),
            e.vault.clone(),
            OutboundClient::new(Duration::from_secs(10)),
        )
        .with_probe_timeout(HELD_PROBE_TIMEOUT);
    pollers.insert(
        SubscriptionProvider::Antigravity,
        Arc::new(ag) as Arc<dyn QuotaPoller>,
    );
    PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    )
}

/// How many times `method` reached the mock servers logging to `path`
/// (`--mock-methods-log`).
pub fn count_of(path: &std::path::Path, method: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|m| *m == method)
        .count()
}

/// Wait until `ready` holds, checking every 20 ms. The deadline only ends a
/// test whose signal never comes: no assertion depends on how long it took.
pub async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {what} within 60 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
