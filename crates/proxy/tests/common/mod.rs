//! Shared test harness: mock upstreams and a proxy wired to an in-memory database.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use http_body_util::BodyExt;
use parking_lot::Mutex;
use pill_router_core::routing::ModelPoolRouter;
use pill_router_core::{ConfigStore, Database, MasterKey, RouterConfig, SharedClock, Vault};
use pill_router_proxy::{ImageFetcher, ProxyDeps, ProxyState, SubscriptionBackend};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

/// Spawn an axum app on 127.0.0.1:0 and return its base URL.
pub async fn spawn(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// SSE response from literal frames, optionally split into several chunks and
/// with an explicit (or absent) content type.
pub fn chunked(chunks: Vec<String>, content_type: Option<&'static str>) -> Response {
    let stream = futures::stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<Bytes, std::io::Error>(Bytes::from(c))),
    );
    let mut r = Response::new(Body::from_stream(stream));
    if let Some(ct) = content_type {
        r.headers_mut().insert("content-type", ct.parse().unwrap());
    }
    r
}

pub fn sse(body: impl Into<String>) -> Response {
    chunked(vec![body.into()], Some("text/event-stream"))
}

pub fn json_resp(status: u16, v: Value) -> Response {
    let mut r = Response::new(Body::from(v.to_string()));
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

/// Records request bodies and hit counts for a mock upstream.
#[derive(Clone, Default)]
pub struct Recorder {
    pub hits: Arc<AtomicUsize>,
    pub bodies: Arc<Mutex<Vec<Value>>>,
    pub headers: Arc<Mutex<Vec<axum::http::HeaderMap>>>,
}

impl Recorder {
    pub fn record(&self, headers: &axum::http::HeaderMap, body: &Bytes) {
        self.hits.fetch_add(1, Ordering::SeqCst);
        self.bodies
            .lock()
            .push(serde_json::from_slice(body).unwrap_or(Value::Null));
        self.headers.lock().push(headers.clone());
    }
    pub fn count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    pub fn last_body(&self) -> Value {
        self.bodies.lock().last().cloned().unwrap_or(Value::Null)
    }
    pub fn last_headers(&self) -> axum::http::HeaderMap {
        self.headers.lock().last().cloned().unwrap_or_default()
    }
}

pub struct Harness {
    pub state: ProxyState,
    pub app: Router,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub router: Arc<ModelPoolRouter>,
}

#[derive(Default)]
pub struct HarnessOpts {
    pub clock: Option<SharedClock>,
    pub backend: Option<Arc<dyn SubscriptionBackend>>,
}

impl Harness {
    pub fn new(toml: &str) -> Self {
        Self::with(toml, HarnessOpts::default())
    }

    pub fn with(toml: &str, opts: HarnessOpts) -> Self {
        let cfg = RouterConfig::parse(toml).expect("config");
        let config = ConfigStore::new(cfg, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let clock = opts.clock.unwrap_or_else(pill_router_core::system_clock);
        let router = Arc::new(ModelPoolRouter::new(clock.clone()));
        let mut deps = ProxyDeps::new(config, router.clone(), db.clone(), vault.clone(), clock);
        deps.backend = opts.backend;
        deps.fetcher = Some(ImageFetcher {
            allow_private: true,
            ..Default::default()
        });
        let state = ProxyState::new(deps);
        let app = pill_router_proxy::router(state.clone());
        Self {
            state,
            app,
            db,
            vault,
            router,
        }
    }

    pub fn add_key(&self, provider: &str, key: &str) {
        self.db
            .add_api_provider_key(&self.vault, provider, &key.into())
            .unwrap();
    }

    pub async fn post(
        &self,
        path: &str,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Bytes) {
        self.post_with(path, body, &[]).await
    }

    pub async fn post_with(
        &self,
        path: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, Bytes) {
        let mut rb = Request::post(path).header("content-type", "application/json");
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        let req = rb.body(Body::from(body.to_string())).unwrap();
        send(self.app.clone(), req).await
    }

    pub async fn get(&self, path: &str) -> (StatusCode, axum::http::HeaderMap, Bytes) {
        send(
            self.app.clone(),
            Request::get(path).body(Body::empty()).unwrap(),
        )
        .await
    }
}

pub async fn send(app: Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Bytes) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes)
}

/// Parse an SSE body into `(event, data-json)` pairs.
pub fn frames(body: &[u8]) -> Vec<(Option<String>, Value)> {
    let mut p = pill_router_proxy::sse::SseParser::new();
    let mut out: Vec<_> = p
        .push(body)
        .into_iter()
        .map(|f| {
            (
                f.event,
                serde_json::from_str(&f.data).unwrap_or(Value::String(f.data)),
            )
        })
        .collect();
    if let Some(f) = p.finish() {
        out.push((
            f.event,
            serde_json::from_str(&f.data).unwrap_or(Value::String(f.data)),
        ));
    }
    out
}

/// Anthropic SSE frames for a simple text reply.
pub fn anthropic_text_sse(text: &str) -> String {
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_up\",\"model\":\"up\",\"usage\":{{\"input_tokens\":10,\"cache_read_input_tokens\":30}}}}}}\n\n\
event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )
}
