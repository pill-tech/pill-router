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
use pill_router_core::{
    ConfigStore, Database, MasterKey, OutboundClient, RouterConfig, SharedClock, Vault,
};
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
        Self::with_http(toml, opts, None)
    }

    /// [`Self::with`], sending upstream requests through `http`.
    pub fn with_http(toml: &str, opts: HarnessOpts, http: Option<OutboundClient>) -> Self {
        let cfg = RouterConfig::parse(toml).expect("config");
        let config = ConfigStore::new(cfg, None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let clock = opts.clock.unwrap_or_else(pill_router_core::system_clock);
        let router = Arc::new(ModelPoolRouter::new(clock.clone()));
        let mut deps = ProxyDeps::new(config, router.clone(), db.clone(), vault.clone(), clock);
        deps.backend = opts.backend;
        deps.http = http;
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

/// Everything logged on this thread while the guard lives (all levels),
/// `log`-crate records included (bridged as production's `init()` does).
///
/// One global subscriber writes each event to its own thread's capture, if
/// any (a `#[tokio::test]` runs the router, its mocks and this test on one
/// thread): a scoped subscriber per test is unreliable, as a parallel test
/// can register a callsite while none is live and its cached interest then
/// hides the event.
#[derive(Clone, Default)]
pub struct LogCapture(Arc<Mutex<Vec<u8>>>);

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<LogCapture>> = const { std::cell::RefCell::new(None) };
}

/// Writes to the calling thread's [`LogCapture`], else nowhere: also when
/// the event fires while the thread's locals are torn down (`try_with`),
/// which a process-wide subscriber can see.
struct ThreadWriter;

impl std::io::Write for ThreadWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let _ = CAPTURE.try_with(|c| {
            if let Ok(c) = c.try_borrow()
                && let Some(cap) = c.as_ref()
            {
                cap.0.lock().extend_from_slice(b);
            }
        });
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Ends this thread's capture.
pub struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE.with(|c| c.borrow_mut().take());
    }
}

impl LogCapture {
    pub fn start() -> (Self, CaptureGuard) {
        static GLOBAL: std::sync::Once = std::sync::Once::new();
        GLOBAL.call_once(|| {
            // `try_init` also installs the `log` bridge (`LogTracer`), as
            // production's `init()` does: reqwest logs through the
            // `log` crate.
            tracing_subscriber::fmt()
                .with_writer(|| ThreadWriter)
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .try_init()
                .expect("one global subscriber and log bridge");
        });
        let cap = Self::default();
        CAPTURE.with(|c| *c.borrow_mut() = Some(cap.clone()));
        (cap, CaptureGuard)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).to_string()
    }
}
