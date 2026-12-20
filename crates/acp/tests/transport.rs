mod common;

use common::{env, serve};
use futures::{SinkExt, StreamExt};
use pill_router_acp::{bridge_io_to_ws, http_router, run_stdio};
use pill_router_core::SubscriptionProvider;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn req(id: i64, method: &str, params: Value) -> String {
    let mut s = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    s.push('\n');
    s
}

/// Read ndjson lines until the response with `id` arrives; returns (notifications, response).
async fn read_until<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    id: i64,
) -> (Vec<Value>, Value) {
    let mut notes = Vec::new();
    loop {
        let line = tokio::time::timeout(Duration::from_secs(15), lines.next_line())
            .await
            .expect("timed out")
            .unwrap()
            .expect("eof");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(id)) && v.get("method").is_none() {
            return (notes, v);
        }
        notes.push(v);
    }
}

fn texts(notes: &[Value]) -> Vec<String> {
    notes
        .iter()
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn stdio_ingress_end_to_end() {
    let e = env("strict_priority");
    // Separate one-way pipes so dropping the client writer is a real EOF.
    let (mut cw, sr) = tokio::io::duplex(1 << 16);
    let (sw, cr) = tokio::io::duplex(1 << 16);
    let router = e.router.clone();
    let server_task = tokio::spawn(async move { run_stdio(router, sr, sw).await });
    let mut lines = BufReader::new(cr).lines();

    cw.write_all(req(1, "initialize", json!({"protocolVersion": 1})).as_bytes())
        .await
        .unwrap();
    let (_, r) = read_until(&mut lines, 1).await;
    assert_eq!(r["result"]["protocolVersion"], 1);

    cw.write_all(b"not json\n").await.unwrap();
    let line = lines.next_line().await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["error"]["code"],
        -32700
    );

    cw.write_all(req(2, "session/new", json!({"cwd": "/tmp", "mcpServers": []})).as_bytes())
        .await
        .unwrap();
    let (_, r) = read_until(&mut lines, 2).await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();

    cw.write_all(
        req(
            3,
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "over stdio"}]}),
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let (notes, r) = read_until(&mut lines, 3).await;
    assert_eq!(r["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes)[0], "echo: over stdio");
    assert!(
        notes
            .iter()
            .all(|n| n["params"]["sessionId"] == sid.as_str())
    );

    drop(cw);
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    // Closing the connection drops the sessions it created.
    assert!(e.router.sessions().is_empty());
}

#[tokio::test]
async fn http_post_and_sse_events() {
    let e = env("strict_priority");
    let base = serve(http_router(e.router.clone())).await;
    let http = reqwest::Client::new();
    let post = |body: Value| {
        let http = http.clone();
        let url = format!("{base}/acp");
        async move { http.post(url).body(body.to_string()).send().await.unwrap() }
    };

    let r: Value = post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r["result"]["agentInfo"]["name"], "pill-router");

    let r: Value = post(json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/tmp", "mcpServers": []}}))
        .await
        .json()
        .await
        .unwrap();
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();

    // Subscribe to the session's event stream before prompting.
    let sse = http
        .get(format!("{base}/acp/events/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut stream = sse.bytes_stream();
        let mut buf = String::new();
        while let Some(Ok(chunk)) = stream.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf.drain(..pos + 2);
                for l in frame.lines() {
                    if let Some(d) = l.strip_prefix("data:")
                        && let Ok(v) = serde_json::from_str::<Value>(d.trim())
                    {
                        let _ = tx.send(v);
                    }
                }
            }
        }
    });

    let r: Value = post(
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "via http"}]}}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(r["result"]["stopReason"], "end_turn");

    let mut got = Vec::new();
    while got.len() < 2 {
        let v = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v["params"]["sessionId"], sid.as_str());
        got.push(v);
    }
    let t = texts(&got);
    assert_eq!(t[0], "echo: via http");
    assert!(t[1].ends_with(&format!(
        "{}",
        e.home(SubscriptionProvider::ClaudeCode, "a1").display()
    )));

    // Notifications are accepted with 202; unknown sessions 404.
    let resp =
        post(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": sid}}))
            .await;
    assert_eq!(resp.status(), 202);
    let resp = http
        .get(format!("{base}/acp/events/pr-missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let resp = http
        .post(format!("{base}/acp"))
        .body("{oops")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn websocket_round_trip() {
    use tokio_tungstenite::tungstenite::Message as T;
    let e = env("strict_priority");
    let base = serve(http_router(e.router.clone())).await;
    let url = format!("{}/acp/ws", base.replace("http://", "ws://"));
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();

    ws.send(T::Text(
        req(1, "session/new", json!({"cwd": "/tmp", "mcpServers": []})).into(),
    ))
    .await
    .unwrap();
    let (_, r) = ws_wait(&mut ws, 1).await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
    ws.send(T::Text(
        req(
            2,
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "over ws"}]}),
        )
        .into(),
    ))
    .await
    .unwrap();
    let (notes, r) = ws_wait(&mut ws, 2).await;
    assert_eq!(r["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes)[0], "echo: over ws");
    ws.close(None).await.unwrap();
}

async fn ws_wait<S>(ws: &mut S, id: i64) -> (Vec<Value>, Value)
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    let mut notes = Vec::new();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(15), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let tokio_tungstenite::tungstenite::Message::Text(t) = m else {
            continue;
        };
        let v: Value = serde_json::from_str(t.as_str()).unwrap();
        if v.get("id") == Some(&json!(id)) && v.get("method").is_none() {
            return (notes, v);
        }
        notes.push(v);
    }
}

#[tokio::test]
async fn stdio_bridge_to_websocket() {
    let e = env("strict_priority");
    let base = serve(http_router(e.router.clone())).await;
    let (mut cw, br) = tokio::io::duplex(1 << 16);
    let (bw, cr) = tokio::io::duplex(1 << 16);
    let bridge = tokio::spawn(async move { bridge_io_to_ws(&base, None, br, bw).await });
    let mut lines = BufReader::new(cr).lines();

    cw.write_all(req(1, "session/new", json!({"cwd": "/tmp", "mcpServers": []})).as_bytes())
        .await
        .unwrap();
    let (_, r) = read_until(&mut lines, 1).await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
    cw.write_all(
        req(
            2,
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "bridged"}]}),
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let (notes, r) = read_until(&mut lines, 2).await;
    assert_eq!(r["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&notes)[0], "echo: bridged");
    // Stdin EOF closes the socket and ends the bridge cleanly.
    drop(cw);
    tokio::time::timeout(Duration::from_secs(5), bridge)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

fn notices(notes: &[Value]) -> usize {
    notes
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "notice")
        .count()
}

#[tokio::test]
async fn websocket_clients_get_notices_only_when_they_declared_them() {
    use tokio_tungstenite::tungstenite::Message as T;
    let e = env("strict_priority");
    for id in ["a1", "a2"] {
        e.set_mode(id, "fast_mode_off");
    }
    let base = serve(http_router(e.router.clone())).await;
    let url = format!("{}/acp/ws", base.replace("http://", "ws://"));
    for declared in [true, false] {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let caps = if declared {
            json!({"session": {"notices": {}}})
        } else {
            json!({})
        };
        ws.send(T::Text(
            req(
                1,
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": caps}),
            )
            .into(),
        ))
        .await
        .unwrap();
        ws_wait(&mut ws, 1).await;
        ws.send(T::Text(
            req(2, "session/new", json!({"cwd": "/tmp", "mcpServers": []})).into(),
        ))
        .await
        .unwrap();
        let (_, r) = ws_wait(&mut ws, 2).await;
        let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
        ws.send(T::Text(
            req(
                3,
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type": "text", "text": "over ws"}]}),
            )
            .into(),
        ))
        .await
        .unwrap();
        let (notes, r) = ws_wait(&mut ws, 3).await;
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert_eq!(notices(&notes), usize::from(declared), "{notes:?}");
        let t = texts(&notes);
        assert_eq!(t[0], "echo: over ws");
        assert!(t.iter().all(|x| !x.contains("Fast mode")), "{t:?}");
        ws.close(None).await.unwrap();
    }
}

#[tokio::test]
async fn http_acp_clients_never_get_notices() {
    // Stateless requests share no connection: a declared `session.notices`
    // holds for nothing after its own request.
    let e = env("strict_priority");
    for id in ["a1", "a2"] {
        e.set_mode(id, "fast_mode_off");
    }
    let base = serve(http_router(e.router.clone())).await;
    let http = reqwest::Client::new();
    let post = |body: Value| {
        let http = http.clone();
        let url = format!("{base}/acp");
        async move {
            http.post(url)
                .body(body.to_string())
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    post(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {"session": {"notices": {}}}}}))
    .await;
    let r = post(json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": "/tmp", "mcpServers": []}}))
    .await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
    let sse = http
        .get(format!("{base}/acp/events/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut stream = sse.bytes_stream();
        let mut buf = String::new();
        while let Some(Ok(chunk)) = stream.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf.drain(..pos + 2);
                for l in frame.lines() {
                    if let Some(d) = l.strip_prefix("data:")
                        && let Ok(v) = serde_json::from_str::<Value>(d.trim())
                    {
                        let _ = tx.send(v);
                    }
                }
            }
        }
    });
    let r = post(
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "via http"}]}}),
    )
    .await;
    assert_eq!(r["result"]["stopReason"], "end_turn");
    // The notice comes first from the harness: by the second text, it
    // would have been seen.
    let mut got = Vec::new();
    while texts(&got).len() < 2 {
        let v = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        got.push(v);
    }
    assert_eq!(notices(&got), 0, "{got:?}");
    assert_eq!(texts(&got)[0], "echo: via http");
}
