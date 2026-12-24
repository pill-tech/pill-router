//! ACP ingress transports: stdio (ndjson), HTTP (`POST /acp` + SSE events) and WebSocket,
//! plus a stdio↔WebSocket bridge for `pill-router acp-stdio --url <router>`.

use axum::Router;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::{SinkExt, StreamExt};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};

use crate::error::{AcpError, AcpResult};
use crate::outbound::{ClientSink, Transport};
use crate::protocol::{Message, RpcError, codes};
use crate::router::{AcpRouter, ConnCtx};
use pill_router_core::CallerIdentity;

/// HTTP sessions idle this long are dropped.
const HTTP_SESSION_IDLE: Duration = Duration::from_secs(6 * 3600);

/// Process one inbound text frame from a connection-oriented transport.
fn handle_frame(router: &Arc<AcpRouter>, text: &str, out: &ClientSink, ctx: &Arc<ConnCtx>) {
    if text.trim().is_empty() {
        return;
    }
    let msg = match Message::parse_str(text) {
        Ok(m) => m,
        Err(e) => {
            let resp = serde_json::json!({"jsonrpc": "2.0", "id": null, "error": e});
            out.send(&resp);
            return;
        }
    };
    let router = router.clone();
    let out = out.clone();
    let ctx = ctx.clone();
    // Requests run concurrently so a long prompt never blocks cancel/responses.
    tokio::spawn(async move {
        if let Some(resp) = router.handle_with(msg, Some(&out), &ctx).await {
            out.send(&resp.to_value());
        }
    });
}

/// Close a finished connection's sessions, saying so if it was cut off for
/// leaving too much unread. Returns whether it was.
fn close_connection(router: &AcpRouter, out: &ClientSink) -> bool {
    // First, so a session opening right now finds its connection gone.
    out.finish();
    let sessions = router.close_sessions_for(out);
    let cut = out.cut_bytes();
    if let Some(queued_bytes) = cut {
        note_disconnected(out.transport(), sessions, queued_bytes);
    }
    cut.is_some()
}

fn note_disconnected(transport: Transport, sessions: usize, queued_bytes: usize) {
    tracing::warn!(
        transport = transport.as_str(),
        sessions,
        queued_bytes,
        "disconnected a client that stopped reading"
    );
}

/// Serve ACP over a byte stream pair (stdin/stdout or in-memory pipes).
/// Returns when the reader reaches EOF, when the writer fails, or (with an
/// error) when the client left too much output unread.
pub async fn run_stdio<R, W>(router: Arc<AcpRouter>, reader: R, writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out, mut queue) = router.channel(Transport::Stdio);
    let watch = out.watch();
    let ctx = Arc::new(ConnCtx::local());
    let write = async {
        let mut w = BufWriter::new(writer);
        while let Some(text) = queue.recv_text().await {
            if w.write_all(text.as_str().as_bytes()).await.is_err()
                || w.write_all(b"\n").await.is_err()
                || w.flush().await.is_err()
            {
                break;
            }
        }
    };
    let read = async {
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await? {
            handle_frame(&router, &line, &out, &ctx);
        }
        Ok(())
    };
    tokio::pin!(write);
    let ended = tokio::select! {
        r = read => r.map(|()| true),
        _ = &mut write => Ok(false),
        _ = watch.cut() => Ok(false),
    };
    // The connection is gone: its sessions (which hold sink clones) go with it.
    let mut cut = close_connection(&router, &out);
    drop(out);
    if matches!(ended, Ok(true)) && !cut {
        // In-flight requests hold sender clones; the writer drains until they finish.
        tokio::select! {
            _ = write => {}
            _ = watch.cut() => {}
        }
        if let Some(queued_bytes) = watch.cut_bytes() {
            note_disconnected(Transport::Stdio, 0, queued_bytes);
            cut = true;
        }
    }
    // A cut ends the writer too: which of the two was seen first says nothing.
    if cut {
        return Err(std::io::Error::other("the client stopped reading"));
    }
    ended.map(|_| ())
}

/// Axum routes: `POST /acp`, `GET /acp/events/{session_id}`, `GET /acp/ws`.
pub fn http_router(router: Arc<AcpRouter>) -> Router {
    Router::new()
        .route("/acp", post(post_acp))
        .route("/acp/events/{session_id}", get(sse_events))
        .route("/acp/ws", get(ws_upgrade))
        .with_state(router)
}

fn caller_of(ext: Option<Extension<CallerIdentity>>) -> CallerIdentity {
    ext.map(|Extension(c)| c).unwrap_or_default()
}

async fn post_acp(
    State(router): State<Arc<AcpRouter>>,
    caller: Option<Extension<CallerIdentity>>,
    body: String,
) -> Response {
    router.prune_idle(HTTP_SESSION_IDLE);
    let ctx = ConnCtx::http(caller_of(caller));
    let msg = match Message::parse_str(&body) {
        Ok(m) => m,
        Err(e) => {
            let v = serde_json::json!({"jsonrpc": "2.0", "id": null, "error": e});
            return (StatusCode::BAD_REQUEST, axum::Json(v)).into_response();
        }
    };
    match router.handle_with(msg, None, &ctx).await {
        Some(resp) => axum::Json(resp.to_value()).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn sse_events(
    State(router): State<Arc<AcpRouter>>,
    caller: Option<Extension<CallerIdentity>>,
    Path(session_id): Path<String>,
) -> Response {
    let ctx = ConnCtx::http(caller_of(caller));
    let (tx, queue) = router.channel(Transport::Sse);
    if !router.attach_owned(&session_id, tx, &ctx) {
        let err = RpcError::new(
            codes::SESSION_NOT_FOUND,
            format!("unknown session `{session_id}`"),
        );
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": err})),
        )
            .into_response();
    }
    let stream = futures::stream::poll_fn(move |cx| queue.poll_text(cx))
        .map(|t| Ok::<Event, Infallible>(Event::default().event("message").data(t.as_str())));
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn ws_upgrade(
    State(router): State<Arc<AcpRouter>>,
    caller: Option<Extension<CallerIdentity>>,
    ws: WebSocketUpgrade,
) -> Response {
    let ctx = Arc::new(ConnCtx::connection("ws", caller_of(caller)));
    ws.on_upgrade(move |socket| serve_ws(router, socket, ctx))
}

async fn serve_ws(router: Arc<AcpRouter>, socket: WebSocket, ctx: Arc<ConnCtx>) {
    let (mut sender, mut receiver) = socket.split();
    let (out, mut queue) = router.channel(Transport::Ws);
    let watch = out.watch();
    let write = async {
        while let Some(text) = queue.recv_text().await {
            if sender.send(WsMessage::Text(text)).await.is_err() {
                break;
            }
        }
    };
    let read = async {
        while let Some(Ok(frame)) = receiver.next().await {
            match frame {
                WsMessage::Text(t) => handle_frame(&router, t.as_str(), &out, &ctx),
                WsMessage::Binary(b) => {
                    if let Ok(t) = std::str::from_utf8(&b) {
                        handle_frame(&router, t, &out, &ctx);
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    };
    // Whichever comes first ends both halves of the socket. A client that
    // stopped reading blocks the writer: no close frame could reach it.
    tokio::select! {
        _ = read => {}
        _ = write => {}
        _ = watch.cut() => {}
    }
    close_connection(&router, &out);
}

/// Turn a router base URL (`http://host:port`, `ws://...`, or a full `/acp/ws`
/// URL) into the WebSocket endpoint.
pub fn ws_endpoint(url: &str) -> AcpResult<String> {
    let mut u =
        url::Url::parse(url).map_err(|e| AcpError::Config(format!("invalid url `{url}`: {e}")))?;
    let scheme = match u.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            return Err(AcpError::Config(format!(
                "unsupported url scheme `{other}`"
            )));
        }
    };
    u.set_scheme(scheme)
        .map_err(|_| AcpError::Config("cannot set websocket scheme".into()))?;
    if !u.path().ends_with("/acp/ws") {
        let base = u.path().trim_end_matches('/').to_string();
        u.set_path(&format!("{base}/acp/ws"));
    }
    Ok(u.to_string())
}

/// Bridge an ndjson byte stream pair to a remote router's `/acp/ws`.
pub async fn bridge_io_to_ws<R, W>(
    url: &str,
    bearer: Option<String>,
    reader: R,
    writer: W,
) -> AcpResult<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    use tokio_tungstenite::tungstenite::Message as TMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let endpoint = ws_endpoint(url)?;
    check_bearer_transport(&endpoint, bearer.is_some())?;
    let mut req = endpoint
        .as_str()
        .into_client_request()
        .map_err(|e| AcpError::Config(format!("bad websocket request: {e}")))?;
    if let Some(token) = bearer {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| AcpError::Config("bearer token is not a valid header value".into()))?;
        req.headers_mut().insert("authorization", value);
    }
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|e| AcpError::Harness(format!("websocket connect failed: {e}")))?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    let upstream = async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            if ws_tx.send(TMessage::Text(line.into())).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.send(TMessage::Close(None)).await;
    };
    let downstream = async move {
        let mut w = writer;
        while let Some(Ok(msg)) = ws_rx.next().await {
            let text = match msg {
                TMessage::Text(t) => t.as_str().to_string(),
                TMessage::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                TMessage::Close(_) => break,
                _ => continue,
            };
            if w.write_all(text.as_bytes()).await.is_err() || w.write_all(b"\n").await.is_err() {
                break;
            }
            let _ = w.flush().await;
        }
    };
    // Stdin EOF sends a close frame; the bridge ends when the router closes the socket.
    let up = tokio::spawn(upstream);
    downstream.await;
    up.abort();
    Ok(())
}

/// Refuse to send a bearer token in clear text to anything but loopback.
/// `wss://` (rustls, webpki roots) is always allowed.
pub fn check_bearer_transport(endpoint: &str, has_bearer: bool) -> AcpResult<()> {
    let u = url::Url::parse(endpoint)
        .map_err(|e| AcpError::Config(format!("invalid url `{endpoint}`: {e}")))?;
    if !has_bearer || u.scheme() == "wss" {
        return Ok(());
    }
    let loopback = match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if loopback {
        Ok(())
    } else {
        Err(AcpError::Config(
            "refusing to send a bearer token over unencrypted ws:// to a non-loopback host; use https:// / wss://".into(),
        ))
    }
}

/// `pill-router acp-stdio --url <router>`: bridge this process's stdio to a running router.
pub async fn bridge_stdio_to_ws(url: &str, bearer: Option<String>) -> AcpResult<()> {
    bridge_io_to_ws(url, bearer, tokio::io::stdin(), tokio::io::stdout()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalization() {
        assert_eq!(
            ws_endpoint("http://127.0.0.1:8317").unwrap(),
            "ws://127.0.0.1:8317/acp/ws"
        );
        assert_eq!(
            ws_endpoint("https://r.example/base/").unwrap(),
            "wss://r.example/base/acp/ws"
        );
        assert_eq!(ws_endpoint("ws://h/acp/ws").unwrap(), "ws://h/acp/ws");
        assert!(ws_endpoint("ftp://h").is_err());
    }

    #[test]
    fn bearer_only_over_tls_or_loopback() {
        assert!(check_bearer_transport("ws://127.0.0.1:8317/acp/ws", true).is_ok());
        assert!(check_bearer_transport("ws://localhost/acp/ws", true).is_ok());
        assert!(check_bearer_transport("ws://[::1]:1/acp/ws", true).is_ok());
        assert!(check_bearer_transport("wss://r.example/acp/ws", true).is_ok());
        assert!(check_bearer_transport("ws://r.example/acp/ws", false).is_ok());
        assert!(check_bearer_transport("ws://r.example/acp/ws", true).is_err());
        assert!(check_bearer_transport("ws://10.0.0.2/acp/ws", true).is_err());
    }
}
