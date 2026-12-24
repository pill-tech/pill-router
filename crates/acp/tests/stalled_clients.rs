//! Clients that stay connected but stop reading: what the router queues for
//! them is limited in bytes, and what happens past the limit is what their
//! transport can recover from.

mod common;

use common::{Env, env, serve, wait_until};
use futures::{SinkExt, StreamExt};
use pill_router_acp::{
    AcpRouter, ClientSink, ConnCtx, Message, PromptEvent, RequestId, RpcError, http_router,
    run_stdio,
};
use pill_router_core::{CallerIdentity, SubscriptionProvider};
use serde_json::{Value, json};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as T;

const MODEL: &str = "claude-opus-5-5";
const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
/// A flood of 400 updates of 64 KiB (25 MiB): more than a queue limited to
/// 1 MiB and the socket buffers between the two ends hold together.
const FLOOD: usize = 400;

fn mode(e: &Env, mode: &str, files: &[(&str, String)]) {
    e.set_mode("a1", mode);
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    for (name, text) in files {
        std::fs::write(home.join(name), text).unwrap();
    }
}

/// `a1` answers every prompt with `count` numbered updates of `size` bytes,
/// asking for permission at `ask` (`first`, `last`, `both` or `none`).
fn flood(e: &Env, count: usize, size: usize, ask: &str) {
    mode(
        e,
        "flood",
        &[
            ("mock-burst-count", count.to_string()),
            ("mock-burst-size", size.to_string()),
            ("mock-flood-ask", ask.to_string()),
        ],
    );
}

fn home_lines(e: &Env, name: &str) -> Vec<String> {
    let home = e.home(SubscriptionProvider::ClaudeCode, "a1");
    std::fs::read_to_string(home.join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn outcomes(e: &Env) -> Vec<String> {
    home_lines(e, "mock-permission-outcomes")
}

async fn wait_for_requests(e: &Env, n: usize) {
    wait_until("the permission request", || {
        e.router.pending_agent_requests() == n
    })
    .await;
}

/// No session, and no harness session holding a slot.
async fn wait_for_release(e: &Env) {
    wait_until("every session closed", || {
        e.router.sessions().is_empty() && e.router.sessions_in_use("a1") == 0
    })
    .await;
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn new_params() -> Value {
    json!({"cwd": "/tmp", "mcpServers": []})
}

fn prompt_params(sid: &str) -> Value {
    json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]})
}

fn allow() -> Value {
    json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
}

/// The number a flood update starts with.
fn number(m: &Value) -> Option<usize> {
    let text = m.pointer("/params/update/content/text")?.as_str()?;
    text.split(' ').next()?.parse().ok()
}

fn is_request(m: &Value) -> bool {
    m["method"] == "session/request_permission"
}

fn all(r: Range<usize>) -> Vec<usize> {
    r.collect()
}

/// A connection whose receive buffer is as small as the system allows, so
/// that a client that does not read stalls its server soon.
async fn small_socket(base: &str) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let addr = base.strip_prefix("http://").unwrap().parse().unwrap();
    socket.connect(addr).await.unwrap()
}

struct Ws(WebSocketStream<TcpStream>);

impl Ws {
    async fn connect(base: &str) -> Self {
        let url = format!("{}/acp/ws", base.replace("http://", "ws://"));
        let stream = small_socket(base).await;
        let (ws, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
        let mut ws = Self(ws);
        // Answered: the server side of the connection is set up.
        ws.call(1, "initialize", json!({"protocolVersion": 1}))
            .await;
        ws
    }

    async fn send(&mut self, v: Value) -> bool {
        self.0.send(T::Text(v.to_string().into())).await.is_ok()
    }

    /// The next message; `None` once the socket ended.
    async fn next(&mut self) -> Option<Value> {
        loop {
            let m = tokio::time::timeout(Duration::from_secs(60), self.0.next())
                .await
                .expect("the socket neither ended nor sent anything");
            match m {
                Some(Ok(T::Text(t))) => return Some(serde_json::from_str(t.as_str()).unwrap()),
                Some(Ok(T::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    /// Read until request `id` is answered: the messages before, the answer.
    async fn answer(&mut self, id: i64) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        loop {
            let m = self.next().await.expect("the socket ended");
            if m["id"] == id && m.get("method").is_none() {
                return (before, m);
            }
            before.push(m);
        }
    }

    async fn call(&mut self, id: i64, method: &str, params: Value) -> (Vec<Value>, Value) {
        assert!(self.send(request(id, method, params)).await);
        self.answer(id).await
    }

    async fn new_session(&mut self) -> String {
        let (_, r) = self.call(2, "session/new", new_params()).await;
        r["result"]["sessionId"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn a_stalled_websocket_client_is_disconnected() {
    let e = env("strict_priority");
    e.router.set_queue_limits(MIB, 64 * MIB);
    flood(&e, FLOOD, 64 * KIB, "first");
    let base = serve(http_router(e.router.clone())).await;
    let mut ws = Ws::connect(&base).await;
    let sid = ws.new_session().await;
    assert!(
        ws.send(request(3, "session/prompt", prompt_params(&sid)))
            .await
    );
    // The client reads nothing more. As at any disconnect, its sessions end
    // and the harness's question is answered for it.
    wait_for_release(&e).await;
    wait_until("the cancelled outcome", || outcomes(&e) == ["cancelled"]).await;
    assert_eq!(e.router.pending_agent_requests(), 0);
    // Both halves of the socket ended, although the writer was blocked: what
    // had been handed to it arrives, then the end.
    let mut got = Vec::new();
    while let Some(m) = ws.next().await {
        got.extend(number(&m));
    }
    assert!(got.len() < FLOOD);
    assert_eq!(got, all(0..got.len()));
}

#[tokio::test]
async fn a_websocket_client_that_never_reads_its_answers_is_disconnected() {
    let e = env("strict_priority");
    e.router.set_queue_limits(64 * KIB, MIB);
    let base = serve(http_router(e.router.clone())).await;
    let mut ws = Ws::connect(&base).await;
    ws.new_session().await;
    assert_eq!(e.router.sessions().len(), 1);
    let mut cut = false;
    for id in 0..500_000 {
        if !ws.send(request(id, "initialize", json!({}))).await {
            cut = true;
            break;
        }
    }
    assert!(cut, "still connected");
    wait_for_release(&e).await;
}

#[tokio::test]
async fn a_stalled_websocket_client_does_not_hold_up_another_one() {
    let e = env("strict_priority");
    flood(&e, FLOOD, 64 * KIB, "none");
    let base = serve(http_router(e.router.clone())).await;
    // Only the stalled one gets the low limit.
    let mut reader = Ws::connect(&base).await;
    e.router.set_queue_limits(MIB, 64 * MIB);
    let mut stalled = Ws::connect(&base).await;
    let (a, b) = (stalled.new_session().await, reader.new_session().await);
    assert_eq!(e.router.sessions_in_use("a1"), 2);
    assert!(
        stalled
            .send(request(3, "session/prompt", prompt_params(&a)))
            .await
    );
    let (got, r) = reader.call(3, "session/prompt", prompt_params(&b)).await;
    assert_eq!(r["result"]["stopReason"], "end_turn");
    let got: Vec<_> = got.iter().filter_map(number).collect();
    assert_eq!(got, all(0..FLOOD));
    wait_until("the stalled client's session closed", || {
        !e.router.has_session(&a)
    })
    .await;
    assert!(e.router.has_session(&b));
}

#[tokio::test]
async fn a_stalled_stdio_client_is_disconnected() {
    let e = env("strict_priority");
    e.router.set_queue_limits(64 * KIB, MIB);
    flood(&e, 200, KIB, "first");
    let (mut to_router, from_client) = tokio::io::duplex(KIB);
    let (to_client, from_router) = tokio::io::duplex(KIB);
    let server = tokio::spawn(run_stdio(e.router.clone(), from_client, to_client));
    let mut lines = BufReader::new(from_router).lines();
    let line = format!("{}\n", request(1, "session/new", new_params()));
    to_router.write_all(line.as_bytes()).await.unwrap();
    let r: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let sid = r["result"]["sessionId"].as_str().unwrap();
    let line = format!("{}\n", request(2, "session/prompt", prompt_params(sid)));
    to_router.write_all(line.as_bytes()).await.unwrap();
    // The client keeps both pipes open and reads nothing more.
    let ended = tokio::time::timeout(Duration::from_secs(60), server)
        .await
        .expect("still connected");
    assert!(ended.unwrap().is_err());
    wait_for_release(&e).await;
    wait_until("the cancelled outcome", || outcomes(&e) == ["cancelled"]).await;
}

#[tokio::test]
async fn a_stdio_client_cut_before_it_was_written_to_is_told_apart_from_a_clean_end() {
    let e = env("strict_priority");
    e.router.set_queue_limits(KIB, KIB);
    // Every line is answered with an error at once, so the limit is passed
    // before the writer gets its first turn.
    let lines = "x\n".repeat(1000);
    for round in 0..40 {
        let (mut to_router, from_client) = tokio::io::duplex(4 * KIB);
        let (to_client, _unread) = tokio::io::duplex(KIB);
        to_router.write_all(lines.as_bytes()).await.unwrap();
        // The client may be gone by then, or not.
        let connected = (round % 2 == 0).then_some(to_router);
        let ended = run_stdio(e.router.clone(), from_client, to_client).await;
        assert!(ended.is_err(), "round {round}");
        drop(connected);
    }
}

/// An `/acp/events` stream read only when the test says so.
struct Events(BufReader<TcpStream>);

impl Events {
    async fn attach(base: &str, sid: &str) -> Self {
        let mut stream = small_socket(base).await;
        // HTTP/1.0: the body is not chunked, and ends with the connection.
        let head = format!("GET /acp/events/{sid} HTTP/1.0\r\nHost: test\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut events = Self(BufReader::new(stream));
        let status = events.line().await.unwrap();
        assert!(status.contains(" 200 "), "{status}");
        while events.line().await.is_some_and(|l| !l.is_empty()) {}
        events
    }

    async fn line(&mut self) -> Option<String> {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(60), self.0.read_line(&mut line))
            .await
            .expect("the stream neither ended nor sent anything");
        read.is_ok_and(|n| n > 0)
            .then(|| line.trim_end().to_string())
    }

    /// The next message; `None` once the stream ended.
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(data) = self.line().await?.strip_prefix("data:") {
                return Some(serde_json::from_str(data.trim()).unwrap());
            }
        }
    }

    /// Every message up to the `n`th permission request, included.
    async fn until_request(&mut self, n: usize) -> Vec<Value> {
        let mut got = Vec::new();
        while got.iter().filter(|m| is_request(m)).count() < n {
            got.push(self.next().await.expect("the stream ended"));
        }
        got
    }

    async fn rest(&mut self) -> Vec<Value> {
        let mut got = Vec::new();
        while let Some(m) = self.next().await {
            got.push(m);
        }
        got
    }
}

async fn post(base: &str, body: Value) -> Value {
    let r = reqwest::Client::new()
        .post(format!("{base}/acp"))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    r.json().await.unwrap_or(Value::Null)
}

/// A session over HTTP with one event stream attached, a prompt running.
async fn http_turn(base: &str) -> (String, Events, JoinHandle<Value>) {
    let r = post(base, request(1, "session/new", new_params())).await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
    let events = Events::attach(base, &sid).await;
    let (url, prompt) = (
        base.to_string(),
        request(2, "session/prompt", prompt_params(&sid)),
    );
    let turn = tokio::spawn(async move { post(&url, prompt).await });
    (sid, events, turn)
}

/// Answer the permission request `asked` over HTTP; the turn then ends.
async fn answer_and_finish(e: &Env, base: &str, asked: &Value, turn: JoinHandle<Value>) {
    post(
        base,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": allow()}),
    )
    .await;
    let r = turn.await.unwrap();
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(outcomes(e), ["allow"]);
    assert_eq!(e.router.pending_agent_requests(), 0);
    // A second answer finds nothing to answer.
    post(
        base,
        json!({"jsonrpc": "2.0", "id": asked["id"], "result": allow()}),
    )
    .await;
    assert_eq!(outcomes(e), ["allow"]);
}

#[tokio::test]
async fn a_stalled_event_stream_is_cut_and_its_session_goes_on() {
    let e = env("strict_priority");
    e.router.set_queue_limits(MIB, 64 * MIB);
    flood(&e, FLOOD, 64 * KIB, "last");
    let base = serve(http_router(e.router.clone())).await;
    let (sid, mut first, turn) = http_turn(&base).await;
    // Asked after the whole flood was sent: far past the limit.
    wait_for_requests(&e, 1).await;
    // The stream ended after what the socket had been handed...
    let mut got = first.rest().await;
    assert!(got.len() < FLOOD);
    assert!(e.router.has_session(&sid));
    assert!(!turn.is_finished());
    // ...and the next one goes on exactly there.
    let mut second = Events::attach(&base, &sid).await;
    got.extend(second.until_request(1).await);
    let asked = got.pop().unwrap();
    let numbers: Vec<_> = got.iter().filter_map(number).collect();
    assert_eq!(numbers, all(0..FLOOD));
    answer_and_finish(&e, &base, &asked, turn).await;
    let last = second.next().await.unwrap();
    assert_eq!(
        last["params"]["update"]["content"]["text"],
        "permission: allow"
    );
}

#[tokio::test]
async fn a_second_event_stream_takes_over_from_a_stalled_one() {
    let e = env("strict_priority");
    flood(&e, FLOOD, 64 * KIB, "last");
    let base = serve(http_router(e.router.clone())).await;
    let (sid, mut first, turn) = http_turn(&base).await;
    wait_for_requests(&e, 1).await;
    // Under its limit, the first stream still looks connected.
    let mut second = Events::attach(&base, &sid).await;
    let rest = second.until_request(1).await;
    let mut got = first.rest().await;
    assert!(got.len() < FLOOD);
    got.extend(rest);
    let asked = got.pop().unwrap();
    let numbers: Vec<_> = got.iter().filter_map(number).collect();
    assert_eq!(numbers, all(0..FLOOD));
    answer_and_finish(&e, &base, &asked, turn).await;
}

#[tokio::test]
async fn an_event_stream_that_disconnects_leaves_its_messages_to_the_next() {
    let e = env("strict_priority");
    flood(&e, FLOOD, 64 * KIB, "last");
    let base = serve(http_router(e.router.clone())).await;
    let (sid, mut first, turn) = http_turn(&base).await;
    wait_for_requests(&e, 1).await;
    let read = number(&first.next().await.unwrap());
    assert_eq!(read, Some(0));
    drop(first);
    let mut second = Events::attach(&base, &sid).await;
    let mut got = second.until_request(1).await;
    let asked = got.pop().unwrap();
    // What the dead socket had been handed is gone; nothing after it is.
    let numbers: Vec<_> = got.iter().filter_map(number).collect();
    assert!(numbers.len() > 1 && numbers.len() < FLOOD);
    assert_eq!(numbers, all(FLOOD - numbers.len()..FLOOD));
    answer_and_finish(&e, &base, &asked, turn).await;
}

#[tokio::test]
async fn a_request_the_dead_socket_took_is_sent_again() {
    let e = env("strict_priority");
    flood(&e, 3, 10, "last");
    let base = serve(http_router(e.router.clone())).await;
    let (sid, mut first, turn) = http_turn(&base).await;
    let asked = first.until_request(1).await.pop().unwrap();
    drop(first);
    let mut second = Events::attach(&base, &sid).await;
    let again = second.until_request(1).await;
    assert_eq!(
        again,
        std::slice::from_ref(&asked),
        "the request alone, unchanged"
    );
    answer_and_finish(&e, &base, &asked, turn).await;
}

#[tokio::test]
async fn a_full_backlog_drops_updates_but_never_a_request() {
    let e = env("strict_priority");
    e.router.set_queue_limits(MIB, 64 * KIB);
    flood(&e, 200, KIB, "both");
    let base = serve(http_router(e.router.clone())).await;
    let r = post(&base, request(1, "session/new", new_params())).await;
    let sid = r["result"]["sessionId"].as_str().unwrap().to_string();
    let (url, prompt) = (
        base.clone(),
        request(2, "session/prompt", prompt_params(&sid)),
    );
    let turn = tokio::spawn(async move { post(&url, prompt).await });
    // Both asked: the whole flood is behind the first request.
    wait_for_requests(&e, 2).await;
    let mut events = Events::attach(&base, &sid).await;
    let got = events.until_request(2).await;
    let numbers: Vec<_> = got.iter().filter_map(number).collect();
    assert!((1..64).contains(&numbers.len()), "{}", numbers.len());
    assert_eq!(numbers, all(200 - numbers.len()..200));
    let asked: Vec<_> = got.iter().filter(|m| is_request(m)).collect();
    assert_ne!(asked[0]["id"], asked[1]["id"]);
    // The older one was pushed out of the backlog, so it comes last.
    for m in [asked[1], asked[0]] {
        post(
            &base,
            json!({"jsonrpc": "2.0", "id": m["id"], "result": allow()}),
        )
        .await;
    }
    let r = turn.await.unwrap();
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(outcomes(&e), ["allow", "allow"]);
}

/// A connection of data-plane key `key`.
fn caller(key: &str) -> ConnCtx {
    ConnCtx::connection(
        "ws",
        CallerIdentity {
            api_key_id: Some(key.into()),
            allowed_models: vec![],
            private: false,
        },
    )
}

async fn call(
    router: &Arc<AcpRouter>,
    ctx: &ConnCtx,
    tx: Option<&ClientSink>,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let msg = Message::request(RequestId::Num(1), method, params);
    match router.handle_with(msg, tx, ctx).await {
        Some(Message::Response { result, .. }) => result,
        other => panic!("{other:?}"),
    }
}

async fn open(e: &Env, ctx: &ConnCtx, tx: Option<&ClientSink>) -> String {
    let r = call(&e.router, ctx, tx, "session/new", new_params())
        .await
        .unwrap();
    r["sessionId"].as_str().unwrap().to_string()
}

/// Start a prompt on `sid` from a connection of `key` that no longer exists.
fn detached_prompt(e: &Env, key: &str, sid: &str) -> JoinHandle<Result<Value, RpcError>> {
    let (router, ctx, params) = (e.router.clone(), caller(key), prompt_params(sid));
    tokio::spawn(async move { call(&router, &ctx, None, "session/prompt", params).await })
}

#[tokio::test]
async fn a_request_moves_with_its_session_to_another_connection() {
    let e = env("strict_priority");
    mode(&e, "permission", &[]);
    let a = caller("k1");
    let (tx, mut rx) = e.router.client_channel();
    let sid = open(&e, &a, Some(&tx)).await;
    let turn = detached_prompt(&e, "k1", &sid);
    let asked = rx.recv().await.unwrap();
    assert!(is_request(&asked));
    drop(rx);

    // Another key gets neither the session nor the request.
    let other = caller("k2");
    let (tx2, _rx2) = e.router.client_channel();
    assert!(!e.router.attach_owned(&sid, tx2, &other));
    let b = caller("k1");
    let (tx3, mut rx3) = e.router.client_channel();
    assert!(e.router.attach_owned(&sid, tx3, &b));
    assert_eq!(rx3.recv().await.unwrap(), asked, "same request, same id");

    let id = RequestId::Str(asked["id"].as_str().unwrap().into());
    for not_the_owner in [&other, &a] {
        e.router
            .handle_client_response_from(not_the_owner, &id, Ok(allow()));
        assert_eq!(e.router.pending_agent_requests(), 1);
    }
    for _ in 0..2 {
        e.router.handle_client_response_from(&b, &id, Ok(allow()));
        assert_eq!(e.router.pending_agent_requests(), 0);
    }
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "end_turn");
    assert_eq!(outcomes(&e), ["allow"]);
}

#[tokio::test]
async fn a_detached_turn_waiting_for_an_answer_is_pruned_when_idle() {
    let e = env("strict_priority");
    mode(&e, "permission", &[]);
    let (tx, mut rx) = e.router.client_channel();
    let sid = open(&e, &caller("k1"), Some(&tx)).await;
    let turn = detached_prompt(&e, "k1", &sid);
    assert!(is_request(&rx.recv().await.unwrap()));
    let idle = Duration::from_millis(1);
    e.router.set_answer_wait(idle);
    tokio::time::sleep(idle * 20).await;
    // A connected client may take as long as it likes, and one that left
    // has the whole idle time to come back.
    assert_eq!(e.router.prune_idle(idle), 0);
    drop(rx);
    assert_eq!(e.router.prune_idle(Duration::from_secs(3600)), 0);
    tokio::time::sleep(idle * 20).await;
    // However soon idle sessions go, a question may be answered for 6 h.
    e.router.set_answer_wait(Duration::from_secs(6 * 3600));
    assert_eq!(e.router.prune_idle(idle), 0);
    e.router.set_answer_wait(idle);
    assert_eq!(e.router.prune_idle(idle), 1);
    assert!(!e.router.has_session(&sid));
    assert_eq!(e.router.pending_agent_requests(), 0);
    turn.await.unwrap().unwrap();
    assert_eq!(outcomes(&e), ["cancelled"]);
    wait_for_release(&e).await;
}

#[tokio::test]
async fn a_detached_turn_that_is_not_waiting_is_never_pruned() {
    let e = env("strict_priority");
    mode(&e, "hang", &[]);
    let sid = open(&e, &caller("k1"), None).await;
    let turn = detached_prompt(&e, "k1", &sid);
    wait_until("the prompt", || {
        home_lines(&e, "mock-methods.log")
            .iter()
            .any(|m| m == "session/prompt")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(e.router.prune_idle(Duration::from_millis(1)), 0);
    assert!(e.router.has_session(&sid));
    e.router.cancel(&sid);
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "cancelled");
}

#[tokio::test]
async fn a_question_whose_prompt_was_dropped_holds_its_session_like_any_idle_one() {
    let e = env("strict_priority");
    mode(&e, "permission", &[]);
    let (tx, mut rx) = e.router.client_channel();
    let sid = open(&e, &caller("k1"), Some(&tx)).await;
    let turn = detached_prompt(&e, "k1", &sid);
    assert!(is_request(&rx.recv().await.unwrap()));
    drop(rx);
    let idle = Duration::from_millis(1);
    tokio::time::sleep(idle * 20).await;
    // While its prompt runs, the question may be answered for 6 h.
    assert_eq!(e.router.prune_idle(idle), 0);
    // Its caller hangs up: no prompt is running anymore.
    turn.abort();
    assert!(turn.await.unwrap_err().is_cancelled());
    assert_eq!(e.router.pending_agent_requests(), 1);
    assert_eq!(e.router.prune_idle(Duration::from_secs(3600)), 0);
    tokio::time::sleep(idle * 20).await;
    assert_eq!(e.router.prune_idle(idle), 1);
    assert_eq!(e.router.pending_agent_requests(), 0);
    wait_for_release(&e).await;
    wait_until("the cancelled outcome", || outcomes(&e) == ["cancelled"]).await;
}

/// The idle limit of the tests that prune as of a later time. They pass that
/// time in, so nothing in them depends on how fast they run.
const IDLE: Duration = Duration::from_secs(3600);

/// A prompt of `k1` on `sid` that goes on until it is cancelled, for a while.
async fn long_prompt(e: &Env, sid: &str) -> JoinHandle<Result<Value, RpcError>> {
    mode(e, "hang", &[]);
    let turn = detached_prompt(e, "k1", sid);
    wait_until("the prompt", || {
        home_lines(e, "mock-methods.log")
            .iter()
            .any(|m| m == "session/prompt")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    turn
}

/// Its caller hangs up: the prompt's future is dropped.
async fn hang_up(turn: JoinHandle<Result<Value, RpcError>>) {
    turn.abort();
    assert!(turn.await.unwrap_err().is_cancelled());
}

/// `sid`, left at `left` or a little later, is kept for `IDLE` from then on
/// and not for longer.
async fn assert_kept_for_the_idle_time(e: &Env, sid: &str, left: Instant) {
    assert_eq!(e.router.prune_idle_at(left + IDLE, IDLE), 0);
    assert!(e.router.has_session(sid));
    let later = Instant::now() + IDLE + Duration::from_millis(1);
    assert_eq!(e.router.prune_idle_at(later, IDLE), 1);
    assert!(!e.router.has_session(sid));
    wait_for_release(e).await;
}

#[tokio::test]
async fn a_long_prompt_whose_client_vanished_keeps_its_session_for_the_idle_time() {
    let e = env("strict_priority");
    let (tx, rx) = e.router.client_channel();
    let sid = open(&e, &caller("k1"), Some(&tx)).await;
    let turn = long_prompt(&e, &sid).await;
    // Its stream closes first, so only the prompt's end keeps the session.
    drop(rx);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let left = Instant::now();
    hang_up(turn).await;
    assert_kept_for_the_idle_time(&e, &sid, left).await;
}

#[tokio::test]
async fn prompts_queued_behind_an_unanswered_question_do_not_keep_its_session() {
    let e = env("strict_priority");
    e.router.set_answer_wait(IDLE);
    mode(&e, "permission", &[]);
    let ctx = caller("k1");
    let (tx, mut rx) = e.router.client_channel();
    let sid = open(&e, &ctx, Some(&tx)).await;
    let stuck = detached_prompt(&e, "k1", &sid);
    assert!(is_request(&rx.recv().await.unwrap()));
    drop(rx);
    tokio::time::sleep(Duration::from_millis(20)).await;
    // From here on, nobody but queued prompts asks for the session.
    let vanished = Instant::now();
    let prompt = || {
        Box::pin(call(
            &e.router,
            &ctx,
            None,
            "session/prompt",
            prompt_params(&sid),
        ))
    };
    let mut hung_up = prompt();
    assert!(futures::poll!(hung_up.as_mut()).is_pending());
    drop(hung_up);
    let mut queued = prompt();
    assert!(futures::poll!(queued.as_mut()).is_pending());
    // Not before the question and the client's absence are old enough.
    assert_eq!(e.router.prune_idle(IDLE), 0);
    assert_eq!(e.router.prune_idle_at(vanished + IDLE, IDLE), 1);
    let refused = queued.await.unwrap_err();
    assert!(
        refused.message.contains("unknown session"),
        "{}",
        refused.message
    );
    stuck.await.unwrap().unwrap();
    assert_eq!(outcomes(&e), ["cancelled"]);
    wait_for_release(&e).await;
    let methods = home_lines(&e, "mock-methods.log");
    let prompts = methods.iter().filter(|m| *m == "session/prompt").count();
    assert_eq!(prompts, 1, "a queued prompt started");
}

#[tokio::test]
async fn a_long_prompt_of_a_client_that_never_listened_keeps_its_session_as_long() {
    let e = env("strict_priority");
    let sid = open(&e, &caller("k1"), None).await;
    let turn = long_prompt(&e, &sid).await;
    let left = Instant::now();
    hang_up(turn).await;
    assert_kept_for_the_idle_time(&e, &sid, left).await;
}

#[tokio::test]
async fn a_client_that_listened_on_after_its_prompt_has_the_idle_time_to_come_back() {
    let e = env("strict_priority");
    let (tx, rx) = e.router.client_channel();
    let sid = open(&e, &caller("k1"), Some(&tx)).await;
    let turn = long_prompt(&e, &sid).await;
    hang_up(turn).await;
    // It listens for longer than the idle time.
    assert_eq!(e.router.prune_idle_at(Instant::now() + IDLE * 2, IDLE), 0);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let left = Instant::now();
    drop(rx);
    assert_kept_for_the_idle_time(&e, &sid, left).await;
}

#[tokio::test]
async fn a_question_an_earlier_turn_left_open_is_neither_sent_again_nor_waited_for() {
    let e = env("strict_priority");
    e.router.set_answer_wait(Duration::from_millis(1));
    mode(&e, "permission", &[]);
    let ctx = caller("k1");
    let (tx, mut rx) = e.router.client_channel();
    let sid = open(&e, &ctx, Some(&tx)).await;
    let turn = detached_prompt(&e, "k1", &sid);
    let asked = rx.recv().await.unwrap();
    assert!(is_request(&asked));
    // The turn is cancelled, and ends without its answer.
    e.router.cancel(&sid);
    turn.await.unwrap().unwrap();
    assert_eq!(outcomes(&e), ["turn-cancelled"]);
    while rx.try_recv().is_some() {}
    drop(rx);
    let (tx, mut rx) = e.router.client_channel();
    assert!(e.router.attach_owned(&sid, tx, &ctx));
    assert!(rx.try_recv().is_none(), "asked again");
    drop(rx);
    // Nor does the next turn, which asked nothing, seem to wait for it.
    mode(&e, "hang", &[]);
    let turn = detached_prompt(&e, "k1", &sid);
    wait_until("the second prompt", || {
        home_lines(&e, "mock-methods.log")
            .iter()
            .filter(|m| *m == "session/prompt")
            .count()
            == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(e.router.prune_idle(Duration::from_millis(1)), 0);
    e.router.cancel(&sid);
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "cancelled");
}

/// An environment whose `session/new` is answered once the returned file
/// exists, so that a connection can end first.
fn held_session_env() -> (Env, std::path::PathBuf) {
    let release = std::env::temp_dir().join(format!("release-{}", uuid::Uuid::new_v4()));
    let mut cfg = common::base_config("strict_priority");
    for binary in cfg.harness.binaries.values_mut() {
        binary.args = vec!["--mock-ag-hold".into(), release.display().to_string()];
    }
    (common::env_with(cfg), release)
}

async fn wait_for_held_session(e: &Env) {
    wait_until("session/new", || {
        home_lines(e, "mock-methods.log")
            .iter()
            .any(|m| m == "session/new")
    })
    .await;
}

#[tokio::test]
async fn a_session_that_was_slow_to_open_is_kept_for_the_idle_time() {
    let (e, release) = held_session_env();
    let router = e.router.clone();
    let opening = tokio::spawn(async move {
        call(&router, &caller("k1"), None, "session/new", new_params()).await
    });
    wait_for_held_session(&e).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let ready = Instant::now();
    std::fs::write(&release, "").unwrap();
    let r = opening.await.unwrap().unwrap();
    let sid = r["sessionId"].as_str().unwrap();
    assert_kept_for_the_idle_time(&e, sid, ready).await;
    std::fs::remove_file(release).unwrap();
}

/// The session a gone connection had asked for was opened, and closed.
async fn assert_opened_and_closed(e: &Env, release: &std::path::Path) {
    std::fs::write(release, "").unwrap();
    wait_until("the late session closed", || {
        home_lines(e, "mock-closed-sessions") == ["mock-1"]
    })
    .await;
    wait_for_release(e).await;
    std::fs::remove_file(release).unwrap();
}

#[tokio::test]
async fn a_session_that_opens_after_its_websocket_closed_is_closed_again() {
    let (e, release) = held_session_env();
    let base = serve(http_router(e.router.clone())).await;
    let mut ws = Ws::connect(&base).await;
    assert!(ws.send(request(2, "session/new", new_params())).await);
    wait_for_held_session(&e).await;
    ws.0.close(None).await.unwrap();
    // The server's end is gone too: it is done with this connection.
    while let Some(Ok(_)) = ws.0.next().await {}
    assert_opened_and_closed(&e, &release).await;
}

#[tokio::test]
async fn a_session_that_opens_after_stdio_ended_is_closed_again() {
    for ends in ["eof", "failed write"] {
        let (e, release) = held_session_env();
        let (mut to_router, from_client) = tokio::io::duplex(KIB);
        let (to_client, from_router) = tokio::io::duplex(KIB);
        let server = tokio::spawn(run_stdio(e.router.clone(), from_client, to_client));
        let line = format!("{}\n", request(1, "session/new", new_params()));
        to_router.write_all(line.as_bytes()).await.unwrap();
        wait_for_held_session(&e).await;
        if ends == "eof" {
            drop(to_router);
            // Let it see the end; what is in flight is still answered.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!server.is_finished());
            assert_opened_and_closed(&e, &release).await;
            let answer = BufReader::new(from_router).lines().next_line().await;
            let answer: Value = serde_json::from_str(&answer.unwrap().unwrap()).unwrap();
            assert!(answer["error"].is_object(), "{answer}");
            server.await.unwrap().unwrap();
        } else {
            drop(from_router);
            let line = format!("{}\n", request(2, "initialize", json!({})));
            to_router.write_all(line.as_bytes()).await.unwrap();
            server.await.unwrap().unwrap();
            assert_opened_and_closed(&e, &release).await;
        }
    }
}

#[tokio::test]
async fn a_connection_that_was_cut_opens_and_prompts_no_session() {
    let e = env("strict_priority");
    e.router.set_queue_limits(KIB, MIB);
    flood(&e, 50, KIB, "none");
    let ctx = caller("k1");
    let (tx, _unread) = e.router.client_channel();
    let sid = open(&e, &ctx, Some(&tx)).await;
    let prompt = prompt_params(&sid);
    call(&e.router, &ctx, Some(&tx), "session/prompt", prompt.clone())
        .await
        .unwrap();
    assert!(tx.is_closed());
    // Its session is about to be closed: no connection takes it over.
    let (other, _rx) = e.router.client_channel();
    for sink in [&tx, &other] {
        let r = call(
            &e.router,
            &ctx,
            Some(sink),
            "session/prompt",
            prompt.clone(),
        )
        .await;
        assert!(r.is_err());
    }
    let r = call(&e.router, &ctx, Some(&tx), "session/new", new_params()).await;
    assert!(r.is_err());
    assert_eq!(e.router.sessions().len(), 1);
    assert_eq!(e.router.close_sessions_for(&tx), 1);
    wait_for_release(&e).await;
}

fn text(t: &str) -> Vec<Value> {
    vec![json!({"type": "text", "text": t})]
}

#[tokio::test]
async fn a_stalled_bridge_caller_ends_its_turn_and_nothing_else() {
    let e = env("strict_priority");
    e.router.set_queue_limits(MIB, 64 * MIB);
    for pinned in [true, false] {
        flood(&e, FLOOD, 64 * KIB, "none");
        let mut rx = if pinned {
            e.router
                .run_prompt_on_account("a1", MODEL, text("go"))
                .await
        } else {
            e.router.run_prompt(MODEL, None, text("go")).await
        }
        .unwrap();
        // The caller reads nothing, yet everything the turn held is freed.
        wait_for_release(&e).await;
        // Reading again, it gets what was queued, without a gap, then an
        // end that blames no account.
        let mut numbers = Vec::new();
        let end = loop {
            match rx.recv().await.expect("the end of the turn") {
                PromptEvent::Update(u) => {
                    numbers.extend(number(&json!({"params": {"update": u}})));
                }
                end => break end,
            }
        };
        assert!(!numbers.is_empty() && numbers.len() < FLOOD);
        assert_eq!(numbers, all(0..numbers.len()));
        assert_eq!(end, PromptEvent::CallerStalled);
        assert!(rx.recv().await.is_none());
        // The account was not locked: the next prompt runs on it.
        mode(&e, "ok", &[]);
        let mut rx = e.router.run_prompt(MODEL, None, text("hi")).await.unwrap();
        let mut last = None;
        while let Some(ev) = rx.recv().await {
            last = Some(ev);
        }
        match last {
            Some(PromptEvent::Done { account_id, .. }) => assert_eq!(account_id, "a1"),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_stalled_bridge_caller_ends_a_turn_that_would_go_on() {
    let e = env("strict_priority");
    e.router.set_queue_limits(MIB, 64 * MIB);
    flood(&e, FLOOD, 64 * KIB, "none");
    mode(&e, "flood", &[("mock-flood-hang", String::new())]);
    let _unread = e
        .router
        .run_prompt_on_account("a1", MODEL, text("go"))
        .await
        .unwrap();
    // Long before the prompt's deadline (10 minutes).
    wait_for_release(&e).await;
    wait_until("the cancel", || {
        home_lines(&e, "mock-methods.log")
            .iter()
            .any(|m| m == "session/cancel")
    })
    .await;
}

#[tokio::test]
async fn a_bridge_caller_that_pauses_keeps_its_reply_until_the_deadline() {
    let e = env("strict_priority");
    e.router.set_tail_capacity(4);
    e.router.set_tail_read_grace(Duration::from_millis(50));
    flood(&e, 100, 10, "none");
    let mut rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("go"))
        .await
        .unwrap();
    // The account is free for others while the caller pauses.
    wait_for_release(&e).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut numbers = Vec::new();
    let end = loop {
        match rx.recv().await.expect("the end of the turn") {
            PromptEvent::Update(u) => numbers.extend(number(&json!({"params": {"update": u}}))),
            end => break end,
        }
    };
    assert_eq!(numbers, all(0..100));
    assert!(matches!(end, PromptEvent::Done { .. }), "{end:?}");
}

#[tokio::test]
async fn a_bridge_caller_that_stalls_at_the_end_is_told_its_reply_was_cut_short() {
    let e = env("strict_priority");
    e.config
        .update(|c| {
            c.acp.prompt_timeout_secs = 1;
            Ok(())
        })
        .unwrap();
    e.router.set_tail_capacity(4);
    e.router.set_tail_read_grace(Duration::from_millis(50));
    flood(&e, 100, 10, "none");
    let mut rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("go"))
        .await
        .unwrap();
    // The turn itself ends well, far under every limit, but its caller is
    // still not reading when the prompt's deadline passes.
    wait_for_release(&e).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut numbers = Vec::new();
    let end = loop {
        match rx.recv().await.expect("the end of the turn") {
            PromptEvent::Update(u) => numbers.extend(number(&json!({"params": {"update": u}}))),
            end => break end,
        }
    };
    assert_eq!(numbers, all(0..4), "the first ones are kept");
    assert_eq!(end, PromptEvent::CallerStalled);
    assert!(rx.recv().await.is_none());
}

#[tokio::test]
async fn everything_the_bridge_holds_for_a_caller_counts_towards_its_limit() {
    let e = env("strict_priority");
    e.router.set_queue_limits(8 * MIB, 64 * MIB);
    flood(&e, 40, MIB, "none");
    let mut rx = e
        .router
        .run_prompt_on_account("a1", MODEL, text("go"))
        .await
        .unwrap();
    wait_for_release(&e).await;
    let mut updates = 0;
    while let Some(ev) = rx.recv().await {
        match ev {
            PromptEvent::Update(_) => updates += 1,
            end => assert_eq!(end, PromptEvent::CallerStalled),
        }
    }
    // Large updates, few enough for any limit on their number.
    assert_eq!(updates, 7);
}
