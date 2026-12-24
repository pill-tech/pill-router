//! The outbound queue of one client connection, limited in bytes.
//!
//! A client that stays connected but stops reading must not make the router
//! hold its output without limit. Every connection therefore has one queue
//! with a byte limit ([`QUEUE_LIMIT`]), and what happens past it depends on
//! the transport:
//!
//! - WebSocket and stdio: the connection ends, and its sessions with it.
//! - Event stream (SSE): the stream is detached and its session goes on. The
//!   router takes the undelivered messages back ([`ClientSink::take_back`]).
//! - HTTP bridge: the turn is cancelled; what was queued can still be read.
//!
//! The queue is shared state rather than a channel, because the reading half
//! of an event stream belongs to the HTTP server, which does not poll it
//! while the socket is blocked: only shared state can be emptied from outside.

use axum::extract::ws::Utf8Bytes;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Bytes one connection may have waiting. One harness line may be 32 MiB
/// (`MAX_HARNESS_LINE`), so the largest message plus normal output fits.
const QUEUE_LIMIT: usize = 64 * 1024 * 1024;
/// Bytes a session keeps while no client is attached: a full queue taken
/// back from a stalled event stream, plus as much again.
const BACKLOG_LIMIT: usize = 128 * 1024 * 1024;
/// Both limits, as one connection's queue and one session's backlog use them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) queue: usize,
    /// Also how many replayed bytes a connection may have waiting before
    /// they count towards `queue`: one session's backlog always fits.
    pub(crate) backlog: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            queue: QUEUE_LIMIT,
            backlog: BACKLOG_LIMIT,
        }
    }
}

/// Charged per message on top of its text, for its place in the queue.
const MESSAGE_CHARGE: usize = 64;
/// An emptied queue with more room than this gives its buffer back.
const KEEP_CAPACITY: usize = 1024;

/// What a connection's queue feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Ws,
    /// Stdio, and in-process clients.
    Stdio,
    Sse,
    /// The HTTP data-plane bridge (one-shot prompts).
    Bridge,
}

impl Transport {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Transport::Ws => "ws",
            Transport::Stdio => "stdio",
            Transport::Sse => "sse",
            Transport::Bridge => "bridge",
        }
    }
}

/// What a queued message is, as far as keeping it for later goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tag {
    Plain,
    /// Decided for one connection: never kept for another.
    Notice,
    /// The agent->client request with this number.
    Request(u64),
}

#[derive(Debug)]
enum Body {
    /// Serialized, so that memory tracks the byte count.
    Text(Utf8Bytes),
    /// Parsed, with its estimated heap size (HTTP bridge only, which reads
    /// it as a value).
    Parsed(Box<(Value, usize)>),
}

/// One message on its way to a client.
#[derive(Debug)]
pub(crate) struct Outgoing {
    body: Body,
    pub(crate) tag: Tag,
    /// Came from the backlog at a re-attach (see [`ClientSink::replay`]).
    replayed: bool,
}

/// A notification or request, serialized from its parts: harness output can
/// be large and frequent, and is not copied into a message value first.
#[derive(Serialize)]
struct Call<'a> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    method: &'a str,
    #[serde(skip_serializing_if = "Value::is_null")]
    params: &'a Value,
}

impl Outgoing {
    /// `method` with `params`: a request if it has an `id`, else a
    /// notification.
    pub(crate) fn call(id: Option<&str>, method: &str, params: &Value, tag: Tag) -> Self {
        let call = Call {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        Self::serialized(serde_json::to_string(&call).unwrap_or_default(), tag)
    }

    pub(crate) fn text(v: &Value, tag: Tag) -> Self {
        Self::serialized(v.to_string(), tag)
    }

    fn serialized(mut text: String, tag: Tag) -> Self {
        // Serializing grows the buffer by doubling: keep only what is counted.
        text.shrink_to_fit();
        Self::shared(text.into(), tag)
    }

    /// A message whose text is held elsewhere too.
    pub(crate) fn shared(text: Utf8Bytes, tag: Tag) -> Self {
        Self {
            body: Body::Text(text),
            tag,
            replayed: false,
        }
    }

    pub(crate) fn parsed(v: Value) -> Self {
        let size = std::mem::size_of::<(Value, usize)>() + heap_size(&v);
        Self {
            body: Body::Parsed(Box::new((v, size))),
            tag: Tag::Plain,
            replayed: false,
        }
    }

    pub(crate) fn cost(&self) -> usize {
        MESSAGE_CHARGE
            + match &self.body {
                Body::Text(t) => t.as_str().len(),
                Body::Parsed(b) => b.1,
            }
    }

    /// The serialized message, sharing its bytes with this one.
    pub(crate) fn message(&self) -> Utf8Bytes {
        match &self.body {
            Body::Text(t) => t.clone(),
            Body::Parsed(b) => b.0.to_string().into(),
        }
    }

    pub(crate) fn into_text(self) -> Utf8Bytes {
        match self.body {
            Body::Text(t) => t,
            Body::Parsed(b) => b.0.to_string().into(),
        }
    }

    pub(crate) fn into_value(self) -> Value {
        match self.body {
            Body::Text(t) => serde_json::from_str(t.as_str()).unwrap_or(Value::Null),
            Body::Parsed(b) => b.0,
        }
    }
}

/// About how many bytes `v` holds on the heap. An object's entries are a
/// buffer of at least four slots that doubles, plus a hash index.
fn heap_size(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.capacity(),
        Value::Array(a) => {
            a.capacity() * std::mem::size_of::<Value>() + a.iter().map(heap_size).sum::<usize>()
        }
        Value::Object(o) if o.is_empty() => 0,
        Value::Object(o) => {
            const ENTRY: usize = std::mem::size_of::<(String, Value)>() + 8 + 9;
            o.len().max(4).next_power_of_two() * ENTRY
                + 16
                + o.iter()
                    .map(|(k, v)| k.capacity() + heap_size(v))
                    .sum::<usize>()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    /// The router ended it: past its limit, or taken back.
    Ended,
    /// The reading half went away on its own.
    Closed,
}

struct State {
    items: VecDeque<Outgoing>,
    /// Cost of the queued messages, replayed ones left out.
    fresh: usize,
    /// Cost of the queued messages that came from a backlog.
    replayed: usize,
    senders: usize,
    phase: Phase,
    /// Bytes queued when the limit was passed.
    over: Option<usize>,
    /// When the phase left [`Phase::Open`].
    closed_at: Option<Instant>,
    /// The connection takes no more sessions (see [`ClientSink::finish`]).
    finishing: bool,
    /// The reading half was dropped, whatever the phase was then.
    reader_gone: bool,
    reader: Option<Waker>,
}

impl State {
    /// Leave [`Phase::Open`] (once: the first reason stays).
    fn leave(&mut self, phase: Phase) {
        if self.phase == Phase::Open {
            self.phase = phase;
            self.closed_at = Some(Instant::now());
        }
    }

    /// The bytes that count towards the queue's limit.
    fn counted(&self, limits: Limits) -> usize {
        self.fresh + self.replayed.saturating_sub(limits.backlog)
    }

    /// End the queue for passing its limit.
    fn cut(&mut self) {
        self.over = Some(self.fresh + self.replayed);
        self.leave(Phase::Ended);
    }

    fn uncount(&mut self, m: &Outgoing) {
        if m.replayed {
            self.replayed -= m.cost();
        } else {
            self.fresh -= m.cost();
        }
    }

    fn take(&mut self) -> VecDeque<Outgoing> {
        self.fresh = 0;
        self.replayed = 0;
        std::mem::take(&mut self.items)
    }

    fn pop(&mut self) -> Option<Outgoing> {
        let m = self.items.pop_front()?;
        self.uncount(&m);
        if self.items.is_empty() && self.items.capacity() > KEEP_CAPACITY {
            self.items = VecDeque::new();
        }
        Some(m)
    }
}

struct Shared {
    transport: Transport,
    limits: Limits,
    state: Mutex<State>,
    /// Signalled when the limit is passed or the reader leaves, and as the
    /// bridge's caller reads.
    changed: Notify,
}

impl Shared {
    fn wake_reader(&self, mut state: parking_lot::MutexGuard<'_, State>) {
        let reader = state.reader.take();
        drop(state);
        if let Some(w) = reader {
            w.wake();
        }
    }
}

/// Why a queue did not take a message.
#[derive(Debug)]
pub(crate) enum Refused {
    /// This message would have passed the limit: the queue just ended.
    Over(Outgoing),
    /// The queue had ended already; its connection is closing.
    Ended,
    /// The client is gone.
    Closed(Outgoing),
}

/// Sending half of one client connection's queue (stdio, WebSocket, SSE or
/// in-process; see [`crate::AcpRouter::client_channel`]).
pub struct ClientSink(Arc<Shared>);

/// Reading half of one client connection's queue.
pub struct ClientQueue(Arc<Shared>);

/// Watches a queue without holding either half of it.
pub(crate) struct Watch(Arc<Shared>);

/// How waiting for a reader to catch up went (see [`Watch::room`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Room {
    Free,
    /// The reader read nothing for too long.
    Stalled,
    /// The reader left.
    Gone,
}

pub(crate) fn channel(transport: Transport, limits: Limits) -> (ClientSink, ClientQueue) {
    let shared = Arc::new(Shared {
        transport,
        limits,
        state: Mutex::new(State {
            items: VecDeque::new(),
            fresh: 0,
            replayed: 0,
            senders: 1,
            phase: Phase::Open,
            over: None,
            closed_at: None,
            finishing: false,
            reader_gone: false,
            reader: None,
        }),
        changed: Notify::new(),
    });
    (ClientSink(shared.clone()), ClientQueue(shared))
}

impl Clone for ClientSink {
    fn clone(&self) -> Self {
        self.0.state.lock().senders += 1;
        Self(self.0.clone())
    }
}

impl Drop for ClientSink {
    fn drop(&mut self) {
        let mut st = self.0.state.lock();
        st.senders -= 1;
        if st.senders == 0 {
            self.0.wake_reader(st);
        }
    }
}

impl std::fmt::Debug for ClientSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientSink")
            .field("transport", &self.0.transport)
            .finish_non_exhaustive()
    }
}

impl ClientSink {
    /// Queue `m`. A queue with nothing (new) waiting takes a message of any
    /// size. Past the limit the queue ends: a WebSocket's or stdio's messages
    /// are dropped with it, an event stream's wait for
    /// [`ClientSink::take_back`], the bridge's can still be read.
    pub(crate) fn push(&self, m: Outgoing) -> Result<(), Refused> {
        let mut st = self.0.state.lock();
        match st.phase {
            Phase::Open => {}
            Phase::Ended => return Err(Refused::Ended),
            // A bridge session ends with its caller; nobody else reads it.
            Phase::Closed if self.0.transport == Transport::Bridge => return Err(Refused::Ended),
            Phase::Closed => return Err(Refused::Closed(m)),
        }
        let cost = m.cost();
        let counted = st.counted(self.0.limits);
        if counted > 0 && counted + cost > self.0.limits.queue {
            st.cut();
            let freed = match self.0.transport {
                Transport::Ws | Transport::Stdio => st.take(),
                Transport::Sse | Transport::Bridge => VecDeque::new(),
            };
            self.0.wake_reader(st);
            self.0.changed.notify_waiters();
            drop(freed);
            return Err(Refused::Over(m));
        }
        st.fresh += cost;
        st.items.push_back(m);
        self.0.wake_reader(st);
        Ok(())
    }

    /// Queue a response of the connection itself.
    pub(crate) fn send(&self, v: &Value) {
        // Refused: the connection is over and the answer has nowhere to go.
        let _ = self.push(Outgoing::text(v, Tag::Plain));
    }

    /// Queue what a session kept while no client was attached. Up to a
    /// backlog's worth of it per connection does not count towards the limit:
    /// a client is cut for what it leaves unread from now on, not for what
    /// was waiting when it came back. An empty queue takes any replay, as it
    /// takes any message; one with messages waiting that this takes past the
    /// limit ends, like in [`ClientSink::push`]. Handed back as a whole if
    /// the client is gone already.
    pub(crate) fn replay(&self, mut items: VecDeque<Outgoing>) -> Result<(), VecDeque<Outgoing>> {
        let mut st = self.0.state.lock();
        if st.phase != Phase::Open {
            return Err(items);
        }
        let empty = st.items.is_empty();
        for m in &mut items {
            m.replayed = true;
            st.replayed += m.cost();
        }
        if empty {
            st.items = items;
        } else {
            st.items.append(&mut items);
        }
        // An event stream serves one session and is replayed to once, empty.
        if !empty && st.counted(self.0.limits) > self.0.limits.queue {
            st.cut();
            let freed = st.take();
            self.0.wake_reader(st);
            self.0.changed.notify_waiters();
            drop(freed);
            return Ok(());
        }
        self.0.wake_reader(st);
        Ok(())
    }

    /// End an event stream and take every message it was not handed yet, in
    /// order (it ends when next polled). Always empty for other transports:
    /// several sessions share their queue.
    pub(crate) fn take_back(&self) -> VecDeque<Outgoing> {
        if self.0.transport != Transport::Sse {
            return VecDeque::new();
        }
        let mut st = self.0.state.lock();
        st.leave(Phase::Ended);
        let mut items = st.take();
        self.0.wake_reader(st);
        for m in &mut items {
            m.replayed = false;
        }
        items
    }

    /// The connection takes no more sessions, and those it has are closed
    /// next. What is queued can still be read.
    pub(crate) fn finish(&self) {
        self.0.state.lock().finishing = true;
    }

    /// Whether the router ended this connection, or is about to (its
    /// sessions are closed with it, never moved to another one).
    pub(crate) fn is_ended(&self) -> bool {
        let st = self.0.state.lock();
        st.finishing || st.phase == Phase::Ended
    }

    /// Whether nobody reads this queue anymore.
    pub fn is_closed(&self) -> bool {
        self.0.state.lock().phase != Phase::Open
    }

    pub(crate) fn closed_at(&self) -> Option<Instant> {
        self.0.state.lock().closed_at
    }

    /// Bytes that were waiting when the limit was passed, if it was.
    pub(crate) fn cut_bytes(&self) -> Option<usize> {
        self.0.state.lock().over
    }

    pub(crate) fn transport(&self) -> Transport {
        self.0.transport
    }

    pub(crate) fn watch(&self) -> Watch {
        Watch(self.0.clone())
    }

    pub(crate) fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Watch {
    pub(crate) fn cut_bytes(&self) -> Option<usize> {
        self.0.state.lock().over
    }

    /// Resolves once `ready` holds.
    async fn until(&self, ready: impl Fn(&State) -> bool) {
        loop {
            // Registered before the check, so no change in between is missed.
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if ready(&self.0.state.lock()) {
                return;
            }
            changed.await;
        }
    }

    /// Resolves once the queue's limit was passed.
    pub(crate) async fn cut(&self) {
        self.until(|st| st.over.is_some()).await;
    }

    /// Resolves once the reading half is gone.
    pub(crate) async fn reader_gone(&self) {
        self.until(|st| st.reader_gone).await;
    }

    /// Wait until fewer than `slots` messages are left to read. A reader
    /// gets `grace` for each message, however slow it is overall, and may
    /// read nothing at all until `keep_until`.
    pub(crate) async fn room(
        &self,
        slots: usize,
        grace: Duration,
        keep_until: Option<tokio::time::Instant>,
    ) -> Room {
        let mut left = usize::MAX;
        loop {
            {
                let st = self.0.state.lock();
                if st.reader_gone {
                    return Room::Gone;
                }
                if st.items.len() < slots {
                    return Room::Free;
                }
                if st.items.len() >= left {
                    return Room::Stalled;
                }
                left = st.items.len();
            }
            let read = self.until(|st| st.reader_gone || st.items.len() < left);
            let give_up = tokio::time::Instant::now() + grace;
            let give_up = keep_until.map_or(give_up, |t| t.max(give_up));
            let _ = tokio::time::timeout_at(give_up, read).await;
        }
    }

    /// Drop all but the first `n` messages waiting.
    pub(crate) fn keep_first(&self, n: usize) {
        let mut freed = VecDeque::new();
        let mut st = self.0.state.lock();
        if st.items.len() > n {
            freed = st.items.split_off(n);
            st.items.shrink_to_fit();
        }
        for m in &freed {
            st.uncount(m);
        }
        drop(st);
        drop(freed);
    }
}

impl ClientQueue {
    fn poll_next(&self, cx: &mut Context<'_>) -> Poll<Option<Outgoing>> {
        let mut st = self.0.state.lock();
        // What an ended event stream still holds belongs to its session.
        if st.phase != Phase::Open && self.0.transport == Transport::Sse {
            return Poll::Ready(None);
        }
        if let Some(m) = st.pop() {
            drop(st);
            if self.0.transport == Transport::Bridge {
                self.0.changed.notify_waiters();
            }
            return Poll::Ready(Some(m));
        }
        if st.phase != Phase::Open || st.senders == 0 {
            return Poll::Ready(None);
        }
        st.reader = Some(cx.waker().clone());
        Poll::Pending
    }

    pub(crate) fn poll_text(&self, cx: &mut Context<'_>) -> Poll<Option<Utf8Bytes>> {
        self.poll_next(cx).map(|m| m.map(Outgoing::into_text))
    }

    pub(crate) fn poll_value(&self, cx: &mut Context<'_>) -> Poll<Option<Value>> {
        self.poll_next(cx).map(|m| m.map(Outgoing::into_value))
    }

    pub(crate) async fn recv_text(&mut self) -> Option<Utf8Bytes> {
        std::future::poll_fn(|cx| self.poll_text(cx)).await
    }

    /// The next message; `None` once the connection is over and (unless it
    /// was cut off) everything was read.
    pub async fn recv(&mut self) -> Option<Value> {
        std::future::poll_fn(|cx| self.poll_value(cx)).await
    }

    /// The next message, if one is waiting.
    pub fn try_recv(&mut self) -> Option<Value> {
        let mut cx = Context::from_waker(Waker::noop());
        match self.poll_value(&mut cx) {
            Poll::Ready(m) => m,
            Poll::Pending => None,
        }
    }

    pub(crate) fn watch(&self) -> Watch {
        Watch(self.0.clone())
    }
}

impl Drop for ClientQueue {
    fn drop(&mut self) {
        let mut st = self.0.state.lock();
        st.leave(Phase::Closed);
        st.reader_gone = true;
        // An event stream's messages stay for its session to take back.
        let freed = match self.0.transport {
            Transport::Sse => VecDeque::new(),
            _ => st.take(),
        };
        drop(st);
        self.0.changed.notify_waiters();
        drop(freed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(n: usize) -> Outgoing {
        Outgoing::text(&json!({ "n": n }), Tag::Plain)
    }

    fn numbers(items: impl IntoIterator<Item = Outgoing>) -> Vec<u64> {
        items
            .into_iter()
            .map(|m| m.into_value()["n"].as_u64().unwrap())
            .collect()
    }

    fn drain(q: &mut ClientQueue) -> Vec<u64> {
        std::iter::from_fn(|| q.try_recv())
            .map(|v| v["n"].as_u64().unwrap())
            .collect()
    }

    /// The cost of `n` of [`msg`] (one digit each).
    fn cost_of(n: usize) -> usize {
        n * msg(0).cost()
    }

    /// Room for exactly `n` of [`msg`], and as many replayed.
    fn room_for(n: usize) -> Limits {
        Limits {
            queue: cost_of(n),
            backlog: cost_of(n),
        }
    }

    #[test]
    fn a_call_serializes_like_its_message() {
        use crate::protocol::{Message, RequestId};
        let id = || RequestId::Str("pr-req-1".into());
        for params in [json!({"b": [1, "é\n"], "a": null}), Value::Null] {
            let of = |id, m: Message| {
                let text = Outgoing::call(id, "x/y", &params, Tag::Plain).into_text();
                assert_eq!(text.as_str(), m.to_value().to_string());
            };
            of(None, Message::notification("x/y", params.clone()));
            of(
                Some("pr-req-1"),
                Message::request(id(), "x/y", params.clone()),
            );
        }
    }

    #[test]
    fn a_connection_past_its_limit_ends_and_frees_its_messages() {
        for transport in [Transport::Ws, Transport::Stdio] {
            let (tx, mut rx) = channel(transport, room_for(3));
            for n in 0..3 {
                tx.push(msg(n)).unwrap();
            }
            assert!(tx.cut_bytes().is_none());
            assert!(matches!(tx.push(msg(3)), Err(Refused::Over(_))));
            assert_eq!(tx.cut_bytes(), Some(cost_of(3)));
            assert!(tx.is_closed() && tx.is_ended());
            assert!(rx.0.state.lock().items.is_empty());
            assert!(rx.try_recv().is_none());
            // Only the first message past the limit reports the cut.
            assert!(matches!(tx.push(msg(4)), Err(Refused::Ended)));
            assert!(tx.take_back().is_empty(), "never taken from a connection");
        }
    }

    #[test]
    fn reading_makes_room() {
        let (tx, mut rx) = channel(Transport::Ws, room_for(2));
        for n in 0..9 {
            tx.push(msg(n)).unwrap();
            if n > 0 {
                assert_eq!(rx.try_recv().unwrap()["n"], n - 1);
            }
        }
        assert!(tx.cut_bytes().is_none());
    }

    #[test]
    fn an_empty_queue_takes_a_message_of_any_size() {
        let big = json!({"n": 7, "pad": "x".repeat(4096)});
        for transport in [Transport::Ws, Transport::Sse, Transport::Bridge] {
            let (tx, mut rx) = channel(transport, room_for(1));
            tx.push(Outgoing::text(&big, Tag::Plain)).unwrap();
            assert_eq!(rx.try_recv().unwrap(), big);
            tx.push(Outgoing::parsed(big.clone())).unwrap();
            assert_eq!(rx.try_recv().unwrap(), big);
            assert!(tx.cut_bytes().is_none());
        }
    }

    #[test]
    fn an_event_stream_past_its_limit_gives_its_messages_back() {
        let (tx, mut rx) = channel(Transport::Sse, room_for(3));
        for n in 0..3 {
            tx.push(msg(n)).unwrap();
        }
        assert_eq!(rx.try_recv().unwrap()["n"], 0);
        tx.push(msg(3)).unwrap();
        assert!(matches!(tx.push(msg(4)), Err(Refused::Over(_))));
        // The stream reads nothing more, whoever comes first.
        assert!(rx.try_recv().is_none());
        assert_eq!(numbers(tx.take_back()), [1, 2, 3]);
        assert!(rx.try_recv().is_none());
    }

    #[test]
    fn a_dropped_event_stream_keeps_its_messages_for_the_session() {
        let (tx, mut rx) = channel(Transport::Sse, room_for(9));
        for n in 0..3 {
            tx.push(msg(n)).unwrap();
        }
        assert_eq!(rx.try_recv().unwrap()["n"], 0);
        drop(rx);
        assert!(tx.is_closed() && !tx.is_ended());
        assert!(matches!(tx.push(msg(3)), Err(Refused::Closed(_))));
        assert_eq!(numbers(tx.take_back()), [1, 2]);
    }

    #[test]
    fn what_the_bridge_queued_before_the_cut_can_still_be_read() {
        let one = || Outgoing::parsed(json!({"n": 1}));
        let (tx, mut rx) = channel(
            Transport::Bridge,
            Limits {
                queue: 2 * one().cost(),
                backlog: 0,
            },
        );
        tx.push(one()).unwrap();
        tx.push(one()).unwrap();
        assert!(matches!(tx.push(one()), Err(Refused::Over(_))));
        assert_eq!(drain(&mut rx), [1, 1]);
        drop(rx);
        assert!(matches!(tx.push(one()), Err(Refused::Ended)));
    }

    #[test]
    fn replayed_messages_count_only_past_a_backlogs_worth() {
        let limits = Limits {
            queue: cost_of(2),
            backlog: cost_of(5),
        };
        let (tx, mut rx) = channel(Transport::Sse, limits);
        tx.replay((0..5).map(msg).collect()).unwrap();
        tx.push(msg(5)).unwrap();
        tx.push(msg(6)).unwrap();
        // Reading a replayed message makes no room for a new one.
        assert_eq!(rx.try_recv().unwrap()["n"], 0);
        assert!(matches!(tx.push(msg(7)), Err(Refused::Over(_))));
        assert_eq!(tx.cut_bytes(), Some(cost_of(6)));
        // Taken back, they count like any other message again.
        let back = tx.take_back();
        assert!(back.iter().all(|m| !m.replayed));
        assert_eq!(numbers(back), [1, 2, 3, 4, 5, 6]);
        // A client that is gone already is replayed nothing.
        let left = tx.replay((0..2).map(msg).collect()).unwrap_err();
        assert_eq!(numbers(left), [0, 1]);
    }

    #[test]
    fn a_connection_replayed_to_again_and_again_is_cut() {
        let limits = Limits {
            queue: cost_of(2),
            backlog: cost_of(3),
        };
        let (tx, mut rx) = channel(Transport::Ws, limits);
        // The exemption, then the limit itself: five waiting is the most.
        tx.replay((0..3).map(msg).collect()).unwrap();
        tx.replay((3..5).map(msg).collect()).unwrap();
        assert!(tx.cut_bytes().is_none());
        // Read, they make room for more.
        assert_eq!(rx.try_recv().unwrap()["n"], 0);
        tx.replay([msg(5)].into()).unwrap();
        assert!(tx.cut_bytes().is_none());
        tx.replay([msg(6)].into()).unwrap();
        assert_eq!(tx.cut_bytes(), Some(cost_of(6)));
        assert!(rx.try_recv().is_none());
        // What counts of a replay leaves less room for new messages.
        let (tx, _rx) = channel(Transport::Ws, limits);
        tx.replay((0..4).map(msg).collect()).unwrap();
        tx.push(msg(4)).unwrap();
        assert!(matches!(tx.push(msg(5)), Err(Refused::Over(_))));
    }

    #[tokio::test]
    async fn readers_and_cut_waiters_are_woken() {
        let (tx, mut rx) = channel(Transport::Ws, room_for(1));
        let cut = tx.watch();
        let waiter = tokio::spawn(async move { cut.cut().await });
        let reader = tokio::spawn(async move {
            let first = rx.recv().await;
            (first, rx)
        });
        tokio::task::yield_now().await;
        tx.push(msg(0)).unwrap();
        let (first, mut rx) = reader.await.unwrap();
        assert_eq!(first.unwrap()["n"], 0);
        tx.push(msg(1)).unwrap();
        assert!(matches!(tx.push(msg(2)), Err(Refused::Over(_))));
        waiter.await.unwrap();
        assert!(rx.recv().await.is_none());
        // The last sender gone ends an open queue once it is drained.
        let (tx, mut rx) = channel(Transport::Stdio, room_for(9));
        let tx2 = tx.clone();
        tx.push(msg(1)).unwrap();
        drop(tx);
        assert_eq!(rx.recv().await.unwrap()["n"], 1);
        let end = tokio::spawn(async move { rx.recv().await });
        tokio::task::yield_now().await;
        drop(tx2);
        assert!(end.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_slow_reader_gets_the_grace_for_every_message() {
        tokio::time::pause();
        let grace = Duration::from_secs(5);
        let (tx, mut rx) = channel(Transport::Bridge, Limits::default());
        for n in 0..9 {
            tx.push(msg(n)).unwrap();
        }
        let watch = rx.watch();
        let (room, rx) = tokio::join!(watch.room(3, grace, None), async {
            for n in 0..7 {
                tokio::time::sleep(grace * 4 / 5).await;
                assert_eq!(rx.try_recv().unwrap()["n"], n);
            }
            rx
        });
        assert_eq!(room, Room::Free);
        // Two are left. Nobody reads them.
        assert_eq!(watch.room(2, grace, None).await, Room::Stalled);
        watch.keep_first(1);
        assert_eq!(tx.0.state.lock().fresh, cost_of(1));
        assert_eq!(watch.room(2, grace, None).await, Room::Free);
        drop(rx);
        assert_eq!(watch.room(2, grace, None).await, Room::Gone);
        watch.reader_gone().await;
    }

    #[tokio::test]
    async fn a_paused_reader_is_waited_for_until_the_deadline() {
        tokio::time::pause();
        let grace = Duration::from_secs(5);
        let start = tokio::time::Instant::now();
        let deadline = start + grace * 10;
        let (tx, mut rx) = channel(Transport::Bridge, Limits::default());
        for n in 0..4 {
            tx.push(msg(n)).unwrap();
        }
        let watch = rx.watch();
        // Long past the grace, it goes on and reads all of it.
        let (room, mut rx) = tokio::join!(watch.room(1, grace, Some(deadline)), async {
            tokio::time::sleep(grace * 9).await;
            assert_eq!(drain(&mut rx), [0, 1, 2, 3]);
            rx
        });
        assert_eq!(room, Room::Free);
        // What it reads just before the deadline earns it the grace again.
        for n in 4..7 {
            tx.push(msg(n)).unwrap();
        }
        let (room, _rx) = tokio::join!(watch.room(1, grace, Some(deadline)), async {
            tokio::time::sleep(grace * 4 / 5).await;
            assert_eq!(rx.try_recv().unwrap()["n"], 4);
            rx
        });
        assert_eq!(room, Room::Stalled);
        let gave_up = start.elapsed();
        let last_read = grace * 9 + grace * 4 / 5;
        assert!(gave_up >= last_read + grace, "{gave_up:?}");
        assert!(gave_up < last_read + grace * 2, "{gave_up:?}");
    }

    #[test]
    fn an_emptied_queue_gives_its_buffer_back() {
        let (tx, mut rx) = channel(Transport::Ws, Limits::default());
        for n in 0..5000 {
            tx.push(msg(n)).unwrap();
        }
        while rx.try_recv().is_some() {}
        assert!(tx.0.state.lock().items.capacity() <= KEEP_CAPACITY);
        assert_eq!(tx.0.state.lock().fresh, 0);
    }

    #[test]
    fn a_parsed_message_is_charged_for_its_structure() {
        let v = json!({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "x".repeat(40)}});
        let (text, parsed) = (v.to_string().len(), Outgoing::parsed(v).cost());
        assert!(parsed > 3 * text, "{parsed} for {text} bytes of text");
    }
}
