//! The request trace never shows the id of a sound file, and is otherwise the
//! one `tower_http` writes. On its own: it needs the process's one global
//! subscriber.

mod common;

use axum::body::Body;
use axum::http::Request;
use common::{get, harness, send};
use std::io::Write;
use std::sync::{Arc, Mutex};
use tower_http::trace::{DefaultMakeSpan, MakeSpan};
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

#[tokio::test]
async fn f6_a_file_id_is_never_traced() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::NEW)
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.clone())
        .init();
    let h = harness().await;
    let id = "sndf_0123456789abcdef0123456789abcdef0123456789abcdef";
    for on in [false, true] {
        h.services
            .config
            .update(|c| {
                c.sound.enabled = on;
                Ok(())
            })
            .unwrap();
        for tail in ["", "?a=1", "/more"] {
            log.take();
            let path = format!("/v1/sound/files/{id}{tail}");
            send(&h.app, get(&path, &[])).await;
            let text = log.take();
            assert!(text.contains("uri=/v1/sound/files/[redacted]"), "{text}");
            assert!(!text.contains("0123456789abcdef"), "{text}");
        }
    }

    // Any other request reads exactly as `tower_http` has it.
    for path in ["/v1/models?x=1", "/v1/mcp/sound", "/healthz"] {
        let req = Request::get(path).body(Body::empty()).unwrap();
        log.take();
        drop(DefaultMakeSpan::new().make_span(&req));
        let theirs = log.take();
        drop(pill_router::app::request_span(&req));
        let ours = log.take();
        assert!(ours.contains(&format!("uri={path}")), "{ours}");
        assert_eq!(ours, theirs);
        send(&h.app, get(path, &[])).await;
        assert!(log.take().contains(&format!("uri={path}")));
    }
}
