//! Wire dialects: request parsing/serialization, upstream stream decoders,
//! client stream writers and non-stream assemblers.

pub(crate) mod answer_format;
pub mod anthropic;
mod call_order;
pub mod gemini;
pub mod media_wire;
pub(crate) mod muse;
pub mod openai_chat;
pub mod openai_responses;

use bytes::Bytes;
use pill_router_core::ApiDialect;
use pill_router_core::config::ResponseFormat;
use serde_json::{Value, json};

use crate::canonical::{
    CanonicalRequest, ErrorKind, FileProvider, FileProviderSet, MediaKind, StreamEvent, Usage,
};
use crate::sse::SseFrame;

/// Decodes upstream SSE frames into neutral events.
pub trait Decoder: Send {
    fn frame(&mut self, frame: &SseFrame) -> Vec<StreamEvent>;
    /// The body ended: the events still held back, and the stop of a reply
    /// that only its body's end finishes.
    fn finish(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }
    /// Payload bytes held back so far, for a caller that caps what it buffers.
    fn held_bytes(&self) -> usize {
        0
    }
    /// The part of [`Decoder::held_bytes`] that is output text or tool call
    /// arguments, for a caller that estimates tokens from it.
    fn held_output_bytes(&self) -> usize {
        0
    }
    /// Hold nothing back from now on, for a caller that writes none of the
    /// events: the events held so far.
    fn stop_holding(&mut self) -> Vec<StreamEvent> {
        Vec::new()
    }
    /// The `data` of each Anthropic `redacted_thinking` block read since the
    /// last call. No event carries it: only its producer is recorded.
    fn take_redacted(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// Encodes neutral events into a client-dialect SSE stream.
pub trait Writer: Send {
    fn write(&mut self, ev: &StreamEvent) -> Vec<Bytes>;
    fn finish(&mut self) -> Vec<Bytes>;
    /// The message id this writer has put on the wire (its own minted one or
    /// the upstream's it forwarded), once it has emitted one.
    fn emitted_message_id(&self) -> Option<&str> {
        None
    }
}

pub fn decoder_for(dialect: ApiDialect) -> Box<dyn Decoder> {
    match dialect {
        ApiDialect::AnthropicMessages => Box::new(anthropic::AnthropicDecoder::default()),
        ApiDialect::OpenaiChat => Box::new(openai_chat::ChatDecoder::default()),
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesDecoder::default()),
        ApiDialect::GeminiNative => Box::new(gemini::GeminiDecoder::default()),
    }
}

/// Decode a complete (non-stream) JSON body.
pub fn decode_json(dialect: ApiDialect, body: &Value) -> Vec<StreamEvent> {
    match dialect {
        ApiDialect::AnthropicMessages => anthropic::decode_json(body),
        ApiDialect::OpenaiChat => openai_chat::decode_json(body),
        ApiDialect::OpenaiResponses => openai_responses::decode_json(body),
        ApiDialect::GeminiNative => gemini::decode_json(body),
    }
}

/// [`Decoder::take_redacted`] for a complete (non-stream) JSON body.
pub(crate) fn redacted_in_json(dialect: ApiDialect, body: &Value) -> Vec<String> {
    if dialect != ApiDialect::AnthropicMessages {
        return Vec::new();
    }
    body.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(anthropic::redacted_data)
        .collect()
}

/// Writer for a client dialect (Gemini is never a client dialect here; it falls back to chat).
pub fn writer_for(client: ApiDialect, model: &str) -> Box<dyn Writer> {
    match client {
        ApiDialect::AnthropicMessages => Box::new(anthropic::AnthropicWriter::new(model)),
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesWriter::new(model)),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {
            Box::new(openai_chat::ChatWriter::new(model))
        }
    }
}

/// Writer for a client dialect that forwards reasoning signatures only when the
/// producing model family matches the client's own family (foreign signatures
/// are stripped; the router keeps them server-side and re-injects them for the
/// right family).
pub fn writer_for_producer(
    client: ApiDialect,
    model: &str,
    producer: pill_router_core::ModelFamily,
) -> Box<dyn Writer> {
    match client {
        ApiDialect::AnthropicMessages => {
            Box::new(anthropic::AnthropicWriter::for_producer(model, producer))
        }
        ApiDialect::OpenaiResponses => Box::new(openai_responses::ResponsesWriter::for_producer(
            model, producer,
        )),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {
            Box::new(openai_chat::ChatWriter::new(model))
        }
    }
}

/// As [`writer_for_producer`], for a reply to Muse Code (a Responses client)
/// when `muse`.
pub(crate) fn writer_for_reply(
    client: ApiDialect,
    model: &str,
    producer: pill_router_core::ModelFamily,
    muse: Option<muse::MuseReply>,
) -> Box<dyn Writer> {
    match muse {
        Some(muse) if client == ApiDialect::OpenaiResponses => Box::new(
            openai_responses::ResponsesWriter::for_producer(model, producer).for_muse(muse),
        ),
        _ => writer_for_producer(client, model, producer),
    }
}

/// Whether signatures produced by `producer` may be shown to a `client`-dialect client.
pub fn client_keeps_signatures(
    client: ApiDialect,
    producer: pill_router_core::ModelFamily,
) -> bool {
    crate::thinking::dialect_family(client).compatible_with(&producer)
}

/// Parse a client request body.
pub fn parse_request(client: ApiDialect, body: &Value) -> Result<CanonicalRequest, String> {
    let mut req = match client {
        ApiDialect::AnthropicMessages => anthropic::parse_request(body)?,
        ApiDialect::OpenaiChat => openai_chat::parse_request(body)?,
        ApiDialect::OpenaiResponses => openai_responses::parse_request(body)?,
        ApiDialect::GeminiNative => return Err("gemini_native is not a client dialect".into()),
    };
    req.origin = Some(client);
    Ok(req)
}

/// Why a request could not be built for an upstream wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// The request itself is invalid (a client 400).
    Invalid(String),
    /// The wire cannot hold a media part of `kind`: the target is skipped
    /// (`media_unsupported`), never sent the request without it.
    MediaUnmapped { kind: MediaKind },
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Invalid(m) => f.write_str(m),
            BuildError::MediaUnmapped { kind } => {
                write!(f, "{} input cannot be sent on this wire", kind.as_str())
            }
        }
    }
}

impl From<String> for BuildError {
    fn from(m: String) -> Self {
        BuildError::Invalid(m)
    }
}

/// Serialize a request for an upstream dialect with the given upstream model id.
/// A media part the wire cannot hold is [`BuildError::MediaUnmapped`]:
/// never dropped.
pub fn build_request(
    upstream: ApiDialect,
    req: &CanonicalRequest,
    upstream_model: &str,
) -> Result<Value, BuildError> {
    build_request_with(upstream, req, upstream_model, ChatExtras::default())
}

/// What a Chat provider is sent of a Responses client's request only when its
/// settings say so: nothing by default.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChatExtras {
    /// Earlier reasoning, as `reasoning_content`
    /// ([`pill_router_core::config::ParamTransforms::send_reasoning_content`]).
    pub send_reasoning: bool,
    /// The answer format, as the `response_format` the model takes
    /// ([`pill_router_core::config::ParamTransforms::response_format`]).
    pub response_format: Option<ResponseFormat>,
}

/// As [`build_request`], with `extras` for a Responses client on a Chat
/// provider; no other client's and no other wire's body changes.
pub(crate) fn build_request_with(
    upstream: ApiDialect,
    req: &CanonicalRequest,
    upstream_model: &str,
    extras: ChatExtras,
) -> Result<Value, BuildError> {
    let extras = match req.origin {
        Some(ApiDialect::OpenaiResponses) => extras,
        _ => ChatExtras::default(),
    };
    // A Responses stored prompt (`prompt`) or conversation state
    // (`previous_response_id`, `conversation`) has no form on any other
    // wire: the router never plans such a target
    // ([`MediaShape::responses_only`]), and a build for one is refused,
    // never sent without it.
    if upstream != ApiDialect::OpenaiResponses
        && let Some(m) = responses_only_refusal(req)
    {
        return Err(BuildError::Invalid(m.into()));
    }
    let mut v = match upstream {
        ApiDialect::AnthropicMessages => anthropic::build_request(req, upstream_model)?,
        ApiDialect::OpenaiChat => openai_chat::build_request(req, upstream_model, extras)?,
        ApiDialect::OpenaiResponses => openai_responses::build_request(req, upstream_model)?,
        ApiDialect::GeminiNative => gemini::build_request(req, upstream_model)?,
    };
    // Unknown fields only travel back to the dialect they came from.
    if req.origin == Some(upstream)
        && let Some(obj) = v.as_object_mut()
    {
        // A same-origin Anthropic build sends the client's `tools` (each
        // tool's own `defer_loading` removed, [`without_defer_loading`])
        // and `tool_choice` as sent, and neither when it sent none (the
        // builder writes a bare canonical tool per named entry, which drops
        // every built-in tool's type and each tool's own keys;
        // [`MediaShape::wire_tools`]). A same-origin chat build sends both
        // as sent too, and neither when it sent none (the builder writes
        // canonical function tools only, which drops a `custom` or hosted
        // tool and each function's own keys such as `strict`, and re-maps
        // the choice).
        //
        // A same-origin chat or Responses build sends the client's
        // `parallel_tool_calls` as sent, from `extra`, in its place there:
        // the builder's own (written only for `false` with a tool,
        // [`CanonicalRequest::one_call_per_turn`]) is removed first, order
        // kept, so the body is the one it was before the builder wrote it.
        // A same-origin Anthropic build's `disable_parallel_tool_use`
        // rides in the client's `tool_choice`, sent as is below.
        if matches!(
            upstream,
            ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses
        ) {
            obj.shift_remove("parallel_tool_calls");
        }
        if matches!(
            upstream,
            ApiDialect::AnthropicMessages | ApiDialect::OpenaiChat
        ) {
            obj.remove("tools");
            obj.remove("tool_choice");
        }
        for (k, val) in &req.extra {
            match (upstream, k.as_str()) {
                // A same-origin Responses build sends what passthrough
                // would: the client's `reasoning` as sent, whole (the
                // builder knows only its `effort`), ...
                // ... and its `tools` and `tool_choice` as sent (the
                // builder writes canonical function tools only, which
                // drops `strict` and every other tool type, and re-maps
                // the choice; [`MediaShape::wire_tools`]), ...
                (ApiDialect::OpenaiResponses, "reasoning" | "tools" | "tool_choice")
                | (ApiDialect::OpenaiChat, "tools" | "tool_choice")
                | (ApiDialect::AnthropicMessages, "tool_choice") => {
                    obj.insert(k.clone(), val.clone());
                }
                (ApiDialect::AnthropicMessages, "tools") => {
                    obj.insert(k.clone(), without_defer_loading(val));
                }
                // ... and its `include`, with any entry the builder asked
                // for that it lacks.
                (ApiDialect::OpenaiResponses, "include") => {
                    let merged = merge_include(val, obj.get(k));
                    obj.insert(k.clone(), merged);
                }
                _ => {
                    obj.entry(k.clone()).or_insert_with(|| val.clone());
                }
            }
        }
    }
    Ok(v)
}

/// A same-origin Anthropic `tools`: the client's value with each object
/// entry's own top-level `defer_loading` removed, every other key as sent
/// (one nested deeper, such as in an `input_schema`, is kept). The
/// rebuild flattens a `tool_result`'s content to text ([`flatten_text`]),
/// which drops the `tool_reference` blocks a client-side tool search
/// returns, so a deferred tool would never load; declared up front,
/// every tool is there from the first turn, as a translation's are. A
/// value that is not an array is sent as is.
fn without_defer_loading(tools: &Value) -> Value {
    let mut out = tools.clone();
    for t in out.as_array_mut().into_iter().flatten() {
        if let Some(o) = t.as_object_mut() {
            o.remove("defer_loading");
        }
    }
    out
}

/// A same-origin Responses `include`: the client's array first, in its
/// order, then each entry of the builder's (`built`) it does not already
/// hold. A client value that is not an array is sent as is, as passthrough
/// would send it.
fn merge_include(client: &Value, built: Option<&Value>) -> Value {
    let Some(entries) = client.as_array() else {
        return client.clone();
    };
    let mut out = entries.clone();
    for e in built.and_then(Value::as_array).into_iter().flatten() {
        if !out.contains(e) {
            out.push(e.clone());
        }
    }
    Value::Array(out)
}

/// Assemble a non-stream client response.
pub fn assemble(client: ApiDialect, model: &str, events: &[StreamEvent]) -> Value {
    assemble_parts(client, model, &Assembled::from_events(events))
}

/// Assemble, stripping signatures the client must not see (see [`writer_for_producer`]).
pub fn assemble_for_producer(
    client: ApiDialect,
    model: &str,
    events: &[StreamEvent],
    producer: pill_router_core::ModelFamily,
) -> Value {
    assemble_parts(
        client,
        model,
        &assembled_for_producer(client, events, producer),
    )
}

/// Reduce events, dropping signatures `client` must not receive.
pub fn assembled_for_producer(
    client: ApiDialect,
    events: &[StreamEvent],
    producer: pill_router_core::ModelFamily,
) -> Assembled {
    let keep = client_keeps_signatures(client, producer);
    let mut a = Assembled::default();
    for ev in events {
        if keep || !matches!(ev, StreamEvent::SignatureDelta { .. }) {
            a.push(ev);
        }
    }
    a
}

/// How often a translated stream gets a sign of life while the upstream only
/// sends keepalives (a long silent think), so a client's read timeout does
/// not fire.
pub(crate) const KEEPALIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// The SSE comment a translated stream sends to stay alive: no event, so
/// clients ignore it (never an empty data frame). A Responses stream sends an
/// event instead once it has started
/// ([`openai_responses::ResponsesWriter`]).
pub(crate) const KEEPALIVE_COMMENT: &[u8] = b": keepalive\n\n";

/// When a translated writer last wrote, for its keepalives.
#[derive(Debug, Clone)]
pub(crate) struct Keepalive {
    last: std::time::Instant,
    every: std::time::Duration,
}

impl Default for Keepalive {
    fn default() -> Self {
        Self::every(KEEPALIVE_EVERY)
    }
}

impl Keepalive {
    pub(crate) fn every(every: std::time::Duration) -> Self {
        Self {
            last: std::time::Instant::now(),
            every,
        }
    }

    /// After a write: bytes went out now.
    pub(crate) fn wrote(&mut self, out: &[Bytes]) {
        if !out.is_empty() {
            self.last = std::time::Instant::now();
        }
    }

    /// Whether the stream has been quiet for the interval.
    pub(crate) fn due(&self) -> bool {
        self.last.elapsed() >= self.every
    }

    /// On upstream progress with nothing to write: a comment when one is due.
    pub(crate) fn on_progress(&mut self, out: &mut Vec<Bytes>) {
        if self.due() {
            out.push(Bytes::from_static(KEEPALIVE_COMMENT));
        }
    }
}

/// Render an already-reduced response for `client`. An OpenAI-wire reply
/// that never matched its schema (Claude `schema_enforcement_failed`)
/// carries no tool calls: they may not match theirs, and these wires have
/// no stop reason that tells a client not to run them. (An Anthropic client
/// gets the stop reason itself; a stream has sent them already; a reply cut
/// off by its context window keeps them, as one cut off at `max_tokens`
/// does.)
pub fn assemble_parts(client: ApiDialect, model: &str, a: &Assembled) -> Value {
    let unusable = a.stop.as_deref() == Some("schema_enforcement_failed");
    let without_calls = |a: &Assembled| {
        let mut a = a.clone();
        a.parts.retain(|p| !matches!(p, OutPart::ToolCall { .. }));
        a
    };
    match client {
        ApiDialect::AnthropicMessages => anthropic::assemble(a, model),
        ApiDialect::OpenaiResponses if unusable => {
            openai_responses::assemble(&without_calls(a), model)
        }
        ApiDialect::OpenaiResponses => openai_responses::assemble(a, model),
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative if unusable => {
            openai_chat::assemble(&without_calls(a), model)
        }
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => openai_chat::assemble(a, model),
    }
}

/// Whether a (normalized) stop reason says the output cannot be used as is:
/// Claude's `schema_enforcement_failed` ("the output never matched your
/// schema: discard it and don't run its tool calls") and
/// `model_context_window_exceeded` (cut off by the context window). OpenAI
/// wires report both as truncated output.
pub(crate) fn output_unusable(stop: &str) -> bool {
    matches!(
        stop,
        "schema_enforcement_failed" | "model_context_window_exceeded"
    )
}

/// Client-dialect error body.
pub fn error_body(client: ApiDialect, kind: &str, message: &str) -> Value {
    match client {
        ApiDialect::AnthropicMessages => {
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
        _ => json!({"error": {"message": message, "type": kind, "code": kind}}),
    }
}

/// The error type a stream writer puts on an in-band upstream error of
/// `kind`: `invalid_request_error` for a request the upstream refused as
/// such (it fails the same on a retry), else the writer's own `default`.
pub(crate) fn in_band_error_type(kind: ErrorKind, default: &'static str) -> &'static str {
    match kind {
        ErrorKind::Invalid => "invalid_request_error",
        _ => default,
    }
}

/// A client-dialect SSE error event, for a stream that fails after the
/// response was committed (no `message_start` or sequence number of its own).
pub fn sse_error_frame(client: ApiDialect, message: &str) -> Bytes {
    let (event, data) = match client {
        ApiDialect::AnthropicMessages => (
            Some("error"),
            json!({"type": "error", "error": {"type": "api_error", "message": message}}),
        ),
        ApiDialect::OpenaiChat => (
            None,
            json!({"error": {"message": message, "type": "upstream_error"}}),
        ),
        ApiDialect::OpenaiResponses => (
            Some("error"),
            json!({"type": "error", "code": "upstream_error", "message": message}),
        ),
        ApiDialect::GeminiNative => (
            None,
            json!({"error": {"code": 503, "message": message, "status": "UNAVAILABLE"}}),
        ),
    };
    let mut out = String::new();
    if let Some(e) = event {
        out.push_str("event: ");
        out.push_str(e);
        out.push('\n');
    }
    out.push_str("data: ");
    out.push_str(&data.to_string());
    out.push_str("\n\n");
    Bytes::from(out)
}

// ---------------------------------------------------------------- media

/// The media kinds a request carries (never `text`).
pub type MediaSet = pill_router_core::ModalitySet;

/// What [`scan_media`] found in a raw client body: the request's media
/// shape, which decides what can carry it ([`crate::media::can_carry`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaShape {
    /// Media kinds of the known media parts (images included), wherever
    /// they sit.
    pub kinds: MediaSet,
    /// Media kinds found inside tool results (`tool_result`, a chat `tool`
    /// message, a `function_call_output`) or system content (a chat or
    /// Responses `system` / `developer` message, a non-string Responses
    /// `instructions`, the Anthropic `system`). A translation keeps only
    /// the text of a tool result or of system content, so non-image ones
    /// reach a same-dialect passthrough target only. Images are the
    /// exception both ways: a tool result's image is lifted by the parser
    /// into a user image right after its turn's tool results (not
    /// passthrough only; one given by file id is [`Self::opaque`]), and a
    /// system image is passthrough only by [`Self::system_images`].
    pub nested: MediaSet,
    /// An image in system content: an `input_image` in a Responses `system`
    /// / `developer` message's content or in a non-string `instructions`,
    /// an `image_url` in a chat `system` / `developer` message's content,
    /// or an `image` block in the Anthropic `system`. The canonical system
    /// is text only, so a translation would drop it: a same-dialect
    /// passthrough target only ([`Self::passthrough_only`]). It counts
    /// toward [`Self::kinds`], [`Self::nested`], the inline cap and the
    /// file-id pin as any image. Images in tool results are lifted instead
    /// ([`Self::nested`]).
    pub system_images: bool,
    /// A part with no canonical form, or none the parser can read: the
    /// parser would send it empty. Same-dialect passthrough only.
    ///
    /// - Anthropic, anywhere (message content, a `tool_result` or the
    ///   `system`): a `content`-source document, an image given by file
    ///   id, an `image` with no `source`, or one whose payload the parser
    ///   reads (`data` for a `base64` source, `url` for any other type
    ///   but `file`) is blank (missing, null, not a string or whitespace).
    /// - Responses, wherever a Responses part is scanned: an `input_image`
    ///   with no non-blank string URL, an `input_file` whose source the
    ///   parser reads (the first present of `file_data`, `file_url`,
    ///   `file_id`) is blank or missing, or an `input_audio` with no inline
    ///   audio the parser reads ([`media_wire::responses_audio`]: a remote
    ///   `audio_url`, headerless audio such as raw PCM, a `file_id`, a
    ///   blank source).
    /// - Chat, in any message's content (a `tool` message's too): an
    ///   `image_url` or `video_url` with no non-blank string URL, an
    ///   `input_audio` with a blank `data`, or a `file` whose source the
    ///   parser reads (`file_data` when present, else `file_id`) is blank
    ///   or missing.
    pub opaque: bool,
    /// The providers whose file ids the request holds: only an API
    /// provider that opted in (`file_ids`) and speaks their family takes
    /// it.
    pub file_ids: FileProviderSet,
    /// Base64-decoded size of every inline media payload, images included.
    pub inline_bytes: u64,
    /// Bytes of the body that inline files take past what each counts as in
    /// a cost estimate: about one image for an image, PDF, audio or video
    /// ([`PRICED_FILE_BYTES`]), else its decoded size ([`file_excess`]).
    pub file_excess: u64,
    /// A Responses stored prompt (`prompt`, non-null): only a Responses API
    /// provider keeps it ([`crate::media::responses_only_ok`]), so no other
    /// target is planned and the template is never dropped.
    pub template: bool,
    /// Responses conversation state (`previous_response_id` or
    /// `conversation`, non-null): kept, like a stored prompt, by a
    /// Responses API provider only ([`crate::media::responses_only_ok`]),
    /// so the upstream never loses the earlier turns it points at. Also set
    /// by [`Self::state_items`].
    pub state: bool,
    /// Responses input items that point at state the upstream stored
    /// ([`is_state_item`]: an `item_reference`, the type-less `{id}` item,
    /// or an `image_generation_call` by `id` with no `result`). They have
    /// no canonical form, so they reach a same-dialect passthrough
    /// Responses API provider only: [`Self::passthrough_only`], and
    /// [`Self::state`] too.
    pub state_items: bool,
    /// Set by a Responses reasoning item by `id`, by an Anthropic
    /// client's non-empty `redacted_thinking` ([`is_redacted_reasoning`]),
    /// or by a chat client's signed or encrypted reasoning
    /// ([`has_pinned_chat_reasoning`]).
    ///
    /// - Responses: a `reasoning` input item by `id` with no
    ///   `encrypted_content` ([`is_reasoning_by_id`]; the router's own
    ///   output shape for a non-OpenAI producer). A translation parses it
    ///   to thinking (signature restored by its text, else dropped as
    ///   unsigned, as any foreign reasoning), and a passthrough Responses
    ///   API provider gets it verbatim. Only a target on the Responses wire
    ///   that would send it on without its stored reasoning cannot take it.
    /// - Anthropic: a message's `redacted_thinking` block with a non-empty
    ///   `data`. The parse has no form for it, so only an Anthropic API
    ///   provider that rebuilds the body (`inline_remote_images`) cannot
    ///   take it: it would send the turn on without reasoning the upstream
    ///   needs. Claude Code HTTP OAuth and a passthrough Anthropic API
    ///   provider get it verbatim, and every other family (an ACP harness
    ///   too) drops it as any foreign reasoning.
    /// - chat: a `user` or `assistant` message's `reasoning_details` entry
    ///   with a non-empty `data` or `signature`, a `thinking_blocks`
    ///   `thinking` with a non-empty `signature` or `redacted_thinking`
    ///   with a non-empty `data`, or a non-empty `reasoning_opaque`
    ///   ([`has_pinned_chat_reasoning`]). The parse reads the text beside
    ///   it, never the payload, so only a chat API provider that rebuilds
    ///   the body (`inline_remote_images`) cannot take it: its rebuild
    ///   drops all thinking. A passthrough chat API provider gets it
    ///   verbatim, and every other family (an ACP harness too) drops it as
    ///   any foreign reasoning.
    ///
    /// Not conversation state, unless some target of the route refuses it
    /// ([`crate::media::reasoning_ids_ok`],
    /// [`crate::media::reasoning_ids_refused`]).
    pub reasoning_ids: bool,
    /// Client content with no canonical form, wherever a parser would drop
    /// it (each a default-deny allow-list; a non-string `type` counts):
    ///
    /// - Responses: input items with none ([`is_uncanonical_item`]:
    ///   `custom_tool_call`, `local_shell_call`, `web_search_call`,
    ///   `mcp_*`, `compaction`, any future type, ...); `message` content
    ///   parts with none ([`is_uncanonical_part`]: `output_audio`, any
    ///   future type, ...), in a message of any role; a message item
    ///   (typed `message` or type-less) of any role with a non-blank `text`
    ///   of its own, which the parse never reads, or with a `content` that
    ///   is not a string, an array or null, or whose `role` is a string other
    ///   than `user`, `assistant`, `system` or `developer`
    ///   ([`is_canonical_responses_role`]); `function_call_output`
    ///   `output` parts with none ([`is_uncanonical_output_part`]:
    ///   `refusal`, any future type, ...); a `refusal` part with a
    ///   non-blank `text` ([`is_refusal_with_unread_text`]); and in a
    ///   non-string `instructions`, an element that is neither a content
    ///   part nor a message item, an unknown part, a message item with a
    ///   non-blank `text` of its own or a `content` that is not a string,
    ///   an array or null, or a number or bool `instructions`
    ///   ([`instruction_element`]); a `reasoning` item whose summary words
    ///   the parse does not read ([`has_unread_reasoning_words`]: a
    ///   `summary` or a `content` that is not an array or null, an element
    ///   of either that is not an object, or an element's non-null,
    ///   non-string `text`).
    /// - chat: parts of any message's content with none
    ///   ([`is_uncanonical_chat_part`]: an unknown type, a non-string
    ///   `type`, and a `refusal` in a `tool`, `system` or `developer`
    ///   message), a `refusal` part with a non-blank `text`
    ///   ([`is_refusal_with_unread_text`]), a `user` or `assistant`
    ///   `content` that is not a string, an array or null, and a message
    ///   whose `role` is a string other than `system`, `developer`, `user`,
    ///   `assistant` or `tool` ([`is_canonical_chat_role`]: legacy
    ///   `function`, an unknown or future role), a message of any role
    ///   with a non-blank `text` of its own, which the parse never reads,
    ///   or a non-null `audio` or message-level `function_call`; in a
    ///   `user` or `assistant` message, a `reasoning_content` or
    ///   `reasoning` that is present and not a string, a `tool_calls` that
    ///   is neither an array nor null, and a `tool_calls` entry that is not
    ///   a function call ([`is_uncanonical_chat_tool_call`]); in a
    ///   `system`, `developer` or `tool` message, a `reasoning_content` or
    ///   `reasoning` with words, and a `tool_calls` other than null or `[]`;
    ///   in a `user` or `assistant` message, structured reasoning the parse
    ///   cannot read ([`is_uncanonical_chat_reasoning`]: a
    ///   `reasoning_details` or `thinking_blocks` that is not an array or
    ///   null, an entry that is not an object or whose `type` is off its
    ///   allow-list, an entry's non-string `text`, `summary`, `data`,
    ///   `signature` or `thinking`, a non-string `reasoning_text` or
    ///   `reasoning_opaque`); in a `system`, `developer` or `tool` message, a
    ///   `reasoning_details` or `thinking_blocks` other than null or `[]`,
    ///   and a `reasoning_text` or `reasoning_opaque` with words; a
    ///   message-level `refusal` that is not a string or null on an
    ///   `assistant`, and one with words on any other role.
    /// - Anthropic: blocks of a message's content, of a `tool_result`'s
    ///   content or of the `system` with none
    ///   ([`is_uncanonical_anthropic_part`]: server tool, MCP, code
    ///   execution and `compaction` blocks in a message, but for
    ///   server-side web search, which is translated as text
    ///   ([`is_web_search_block`]); `container_upload`, `search_result`, a
    ///   `tool_reference` outside a `tool_result`, any future type, ...),
    ///   a message `content` that is not a string, an array or null, a
    ///   message whose `role` is a string other than `user` or `assistant`
    ///   ([`is_canonical_anthropic_role`]), a message with a non-blank
    ///   `text` of its own, and web search blocks in the request's last
    ///   message when it is an `assistant` one (a paused server-tool loop,
    ///   which only the API that issued it can resume), and a `document`
    ///   of a known source type whose payload (`data`, `url` or `file_id`)
    ///   is present, not null and not a string
    ///   ([`has_unread_document_source`]), in a message, a `tool_result` or
    ///   the `system`.
    /// - Every wire: a text part whose `text` is present and not a string
    ///   ([`has_unread_text`]), wherever a part is read by its `text`.
    ///
    /// Every translation and every rebuild would lose them: they reach a
    /// passthrough target only ([`Self::passthrough_only`]), and the 400
    /// names them by the client's wire
    /// ([`crate::media::wire_items_noun`]). Not conversation state (no
    /// stored state is pointed at): a passthrough Codex HTTP OAuth account
    /// takes Responses ones too.
    pub wire_items: bool,
    /// Tool definitions with no canonical form, on the client's wire:
    /// - Responses: `tools` entries or a `tool_choice`
    ///   ([`is_uncanonical_tool`], [`is_uncanonical_tool_choice`]: a
    ///   `custom` tool, a hosted one such as `web_search` or `mcp`,
    ///   `allowed_tools`, ...). The parser keeps function tools only, so a
    ///   translation would serve the request with none of them.
    /// - Anthropic: `tools` entries ([`is_uncanonical_anthropic_tool`]:
    ///   server tools such as `web_search_*`, Anthropic-schema client tools
    ///   such as `bash_*`, ...) and a declared `mcp_servers`
    ///   ([`declares_mcp_servers`]). A translation would declare them as
    ///   plain functions the target cannot run.
    /// - Chat: `tools` entries or a `tool_choice`
    ///   ([`is_uncanonical_chat_tool`], [`is_uncanonical_chat_tool_choice`]:
    ///   a `custom` tool, a hosted or future type, `allowed_tools`, ...),
    ///   the legacy `functions` (but `[]`) and `function_call` (but `auto`
    ///   and `none`), and a `web_search_options`. The parser keeps function
    ///   tools only and reads none of the rest, so a translation would drop
    ///   them.
    ///
    /// A `tools` value that is neither an array nor null counts too. Gemini
    /// native is no client wire, so it sets no mark. Unlike
    /// [`Self::wire_items`] they are not passthrough only: a same-origin
    /// rebuild sends the client's `tools` and `tool_choice` verbatim
    /// ([`build_request`]; an Anthropic one removes each tool's own
    /// `defer_loading`, and its `mcp_servers` travels in `extra`, as do a
    /// chat client's `functions`, `function_call` and
    /// `web_search_options`),
    /// so any target whose upstream wire is the client's takes them
    /// ([`crate::media::same_wire`]), an `inline_remote_images` API
    /// provider included. A translation and every ACP harness never do.
    /// Not conversation state.
    ///
    /// The one exception is [`Self::chat_tools`].
    pub wire_tools: bool,
    /// The [`Self::wire_tools`] of a Muse Code request that are all named
    /// functions in namespaces, with a canonical `tool_choice`: an API
    /// provider on the Chat wire takes them too, translated ([`muse`]). Set
    /// only beside [`Self::wire_tools`]; its rule is
    /// [`crate::media::wire_tools_ok`].
    pub chat_tools: bool,
    /// The request is Muse Code's ([`muse::is_muse_request`]), whose replies
    /// have a form of their own ([`muse::MuseReply`]).
    pub muse: bool,
}

/// The pre-W2 name of [`MediaShape`].
pub type MediaScan = MediaShape;

impl MediaShape {
    /// Whether the request carries any media at all (a file id, an opaque
    /// part, a stored prompt, conversation state, reasoning pinned by `id`
    /// (a Responses item by `id`, an Anthropic `redacted_thinking`, or a
    /// chat client's signed or encrypted reasoning), an
    /// input item or content part with no canonical form or a tool
    /// definition with none counts).
    pub fn is_empty(&self) -> bool {
        self.kinds.media().is_empty()
            && !self.opaque
            && self.file_ids.is_empty()
            && !self.responses_only()
            && !self.reasoning_ids
            && !self.wire_items
            && !self.wire_tools
    }

    /// Whether the request holds a field only the Responses wire has a
    /// form for: a stored prompt ([`Self::template`]) or conversation
    /// state ([`Self::state`]).
    pub fn responses_only(&self) -> bool {
        self.template || self.state
    }

    /// What the client is told no target keeps, when
    /// [`Self::responses_only`]: `a stored prompt`, `conversation state`,
    /// or both.
    pub fn responses_only_noun(&self) -> Option<&'static str> {
        match (self.template, self.state) {
            (true, false) => Some("a stored prompt"),
            (false, true) => Some("conversation state"),
            (true, true) => Some("a stored prompt and conversation state"),
            (false, false) => None,
        }
    }

    /// Whether some part reaches a same-dialect passthrough target only
    /// (nested non-image media, an image in system content,
    /// [`Self::system_images`], an opaque part, a stored-state input item,
    /// [`Self::state_items`], or content with no canonical form,
    /// [`Self::wire_items`]).
    pub fn passthrough_only(&self) -> bool {
        self.opaque
            || self.state_items
            || self.wire_items
            || self.system_images
            || !self.nested.non_image().is_empty()
    }

    /// A shape of just these media kinds (top level, nothing else).
    pub fn of_kinds(kinds: MediaSet) -> Self {
        MediaShape {
            kinds,
            ..MediaShape::default()
        }
    }
}

/// The media kinds in a raw `client`-dialect body (see [`scan_media`]).
pub fn media_kinds(client: ApiDialect, body: &Value) -> MediaSet {
    scan_media(client, body).kinds
}

/// Scan a raw client body for its known media parts (the body as sent, so
/// it covers same-dialect passthrough as well as translation):
///
/// - chat: `image_url`, `input_audio`, `file`, `video_url` (a `tool`,
///   `system` or `developer` message's parts are nested; an image in the
///   latter two marks [`MediaShape::system_images`]; one with a blank or
///   missing source marks [`MediaShape::opaque`]; a part type off
///   [`is_uncanonical_chat_part`]'s allow-list for its message's role, in
///   any message, marks [`MediaShape::wire_items`], and so do a `refusal`
///   part with a non-blank `text` ([`is_refusal_with_unread_text`]),
///   a `user` or `assistant` `content` that is not a string, an array or
///   null, a string `role` other than `system`, `developer`, `user`,
///   `assistant` or `tool`, [`is_canonical_chat_role`], a message's own
///   non-blank `text`, a non-null `audio` or message-level
///   `function_call`, a text part with a non-string `text`,
///   [`has_unread_text`], a `user` or `assistant` `reasoning_content` or
///   `reasoning` that is not a string or null, `tool_calls` that is not an
///   array or null, or a `tool_calls` entry off
///   [`is_uncanonical_chat_tool_call`]'s allow-list, structured reasoning
///   off [`is_uncanonical_chat_reasoning`]'s, and an assistant `refusal`
///   that is not a string or null, and a `system`, `developer` or `tool`
///   message's `reasoning_content`, `reasoning`, `reasoning_text` or
///   `reasoning_opaque` with words, `tool_calls`, `reasoning_details` or
///   `thinking_blocks` other than null or `[]`, and any other role's
///   `refusal` with words; a `user` or `assistant` message's signed or
///   encrypted reasoning, [`has_pinned_chat_reasoning`], marks
///   [`MediaShape::reasoning_ids`]); a `tools` entry off
///   [`is_uncanonical_chat_tool`]'s allow-list, a `tool_choice` off
///   [`is_uncanonical_chat_tool_choice`]'s, a `tools` that is neither an
///   array nor null, a legacy `functions` other than null or `[]`, a
///   `function_call` other than null, `auto` or `none`, and a non-null
///   `web_search_options` mark [`MediaShape::wire_tools`]
/// - responses: `input_image`, `input_file`, `input_audio` (inside a
///   `function_call_output`'s `output`, a `system` / `developer` message
///   or a non-string `instructions`: nested, and an image in the latter
///   two marks [`MediaShape::system_images`]; one with a blank or missing
///   source marks [`MediaShape::opaque`]; a stored prompt's `prompt.variables`
///   values, or arrays of them: nested and opaque, and the `prompt` itself
///   marks the shape a [`MediaShape::template`]; a `previous_response_id`
///   or `conversation` marks it [`MediaShape::state`], and so does an input
///   item that points at stored state, [`MediaShape::state_items`]; a
///   reasoning item by `id` marks it [`MediaShape::reasoning_ids`]; a
///   message part off [`is_uncanonical_part`]'s allow-list, a `refusal`
///   part with a non-blank `text` ([`is_refusal_with_unread_text`]), a
///   text part with a non-string `text` ([`has_unread_text`]: a tool
///   output's parts and a bare `input_text` too), and a message item with
///   a non-blank `text` of its own or a `content` that is not a string, an
///   array or null, in `input` or a non-string `instructions`, mark
///   [`MediaShape::wire_items`], and so does a message item in `input`
///   whose `role` is a string other than `user`, `assistant`, `system` or
///   `developer`, [`is_canonical_responses_role`])
/// - anthropic: `image`, `document` (inside a `tool_result` or the
///   top-level `system`: nested; an image in the latter marks
///   [`MediaShape::system_images`], and an image with no `source` or a
///   blank payload, anywhere, marks [`MediaShape::opaque`]); a block type off
///   [`is_uncanonical_anthropic_part`]'s allow-list for where it is (a
///   message's content, a `tool_result`'s or the `system`) marks
///   [`MediaShape::wire_items`], and so do a message `content` that is
///   not a string, an array or null, a string `role` other than `user` or
///   `assistant` ([`is_canonical_anthropic_role`]), a message's own
///   non-blank `text`, a text block with a non-string `text`
///   ([`has_unread_text`]: in a message, a `tool_result` or the `system`),
///   and web search blocks in the request's last message when it is an
///   `assistant` one (a paused server-tool loop, [`is_web_search_block`]);
///   a message's `container_upload` with a string `file_id` notes an
///   Anthropic file id
///   ([`MediaShape::file_ids`]); a message's `redacted_thinking` with a
///   non-empty `data` marks [`MediaShape::reasoning_ids`]
/// - gemini: `inlineData` / `fileData`, classified by MIME type
///
/// Nested parts are those inside content the parsers flatten to text (tool
/// results and system content), so a translation would lose them:
/// passthrough only (ruling W2-R2). A tool result's image is the
/// exception: every parser lifts it to a user image placed after its
/// turn's tool results, so it is carried like any image (one by file id
/// stays opaque). A system image is not lifted:
/// [`MediaShape::system_images`].
///
/// Files are classified by their MIME type, else their file name's
/// extension, else as a plain `file`; a file container (chat `file`,
/// Responses `input_file`) or an Anthropic `document` is never `image`
/// ([`never_image`]): an image-typed one counts as `file`, and Anthropic
/// text and content documents are `file` too. File ids are noted by
/// provider. The parts [`MediaShape::opaque`] lists are opaque: an
/// Anthropic `content` document, an image given by file id, and media
/// whose source the parser reads is blank or missing (an Anthropic
/// `image` with no `source` or a blank payload, anywhere; a chat
/// `image_url`, `video_url`, `input_audio` or `file`, and a Responses
/// `input_image`, `input_file` or `input_audio`, with a blank source).
/// Any other part (text, tool use, `search_result`, ...) is no media
/// kind.
pub fn scan_media(client: ApiDialect, body: &Value) -> MediaShape {
    let mut s = MediaShape::default();
    match client {
        ApiDialect::AnthropicMessages => {
            // System blocks are flattened to text like tool results: nested.
            // The system text keeps no image: passthrough only.
            let system = body.get("system");
            s.system_images |= arr(system).any(|b| str_at(b, "type") == Some("image"));
            scan_anthropic(system, &mut s, 1, AnthropicContent::System);
            let last = arr(body.get("messages")).last();
            for m in arr(body.get("messages")) {
                // A string role off the allow-list (`system`, `tool`, an
                // unknown or future role): the parser would read it as a
                // `user` message. A missing or non-string role is still
                // read as `user`.
                s.wire_items |= str_at(m, "role").is_some_and(|r| !is_canonical_anthropic_role(r));
                // The parse reads a message's `content` only: a non-blank
                // `text` of its own would be lost.
                s.wire_items |= has_words(m.get("text"));
                let content = m.get("content");
                s.wire_items |= is_unreadable_content(content);
                scan_anthropic(content, &mut s, 0, AnthropicContent::Message);
            }
            // A paused server-tool loop: the last message is an assistant
            // turn holding web search blocks (resent after `pause_turn`),
            // which only the API that issued it can resume. Translated
            // anywhere else ([`is_web_search_block`]).
            s.wire_items |= last.is_some_and(|m| {
                str_at(m, "role") == Some("assistant")
                    && arr(m.get("content")).any(is_web_search_block)
            });
            // A `tools` that is neither an array nor null holds nothing the
            // parser reads: default-deny marks it too.
            let tools = body.get("tools").filter(|t| !t.is_null());
            s.wire_tools = tools.is_some_and(|t| !t.is_array())
                || arr(tools).any(is_uncanonical_anthropic_tool)
                || declares_mcp_servers(body.get("mcp_servers"));
        }
        ApiDialect::OpenaiChat => {
            for m in arr(body.get("messages")) {
                let role = str_at(m, "role");
                // A string role off the allow-list (legacy `function`, an
                // unknown or future role): the parser would read it as a
                // `user` message, so it has no canonical form. A missing or
                // non-string role is still read as `user`.
                s.wire_items |= role.is_some_and(|r| !is_canonical_chat_role(r));
                // The parse reads a message's `content` only, of any role:
                // a non-blank `text` of its own would be lost.
                s.wire_items |= has_words(m.get("text"));
                // Nor does it read an assistant's `audio` (a reference to
                // audio the issuing API stored) or a legacy message-level
                // `function_call`, of any role. Null is not marked: the
                // SDKs echo an assistant message back with both null.
                s.wire_items |= present(m, "audio") || present(m, "function_call");
                let system = matches!(role, Some("system" | "developer"));
                let nested = system || role == Some("tool");
                let tool_calls = m.get("tool_calls").filter(|t| !t.is_null());
                let within = if nested {
                    // The parser keeps only the text of these (and a
                    // `tool`'s `tool_call_id`): reasoning with words, or
                    // any `tool_calls` but `[]`, would be lost.
                    s.wire_items |=
                        has_words(m.get("reasoning_content")) || has_words(m.get("reasoning"));
                    s.wire_items |=
                        tool_calls.is_some_and(|t| t.as_array().is_none_or(|a| !a.is_empty()));
                    // Nor any structured reasoning (`reasoning_details`,
                    // `thinking_blocks` other than null or `[]`, a
                    // `reasoning_text` or `reasoning_opaque` with words), nor
                    // a `refusal` with words.
                    s.wire_items |= ["reasoning_details", "thinking_blocks"]
                        .into_iter()
                        .any(|k| is_non_empty_list(m.get(k)))
                        || has_words(m.get("reasoning_text"))
                        || has_words(m.get("reasoning_opaque"))
                        || has_words(m.get("refusal"));
                    ChatContent::Flattened
                } else {
                    // `user`, `assistant`, and any role read as `user`.
                    s.wire_items |= is_unreadable_content(m.get("content"));
                    // The parser reads the first non-empty string of
                    // `reasoning_content`, `reasoning` as thinking: either
                    // key that is not a string would be lost.
                    s.wire_items |= has_unread_source(m, "reasoning_content")
                        || has_unread_source(m, "reasoning");
                    // A `tool_calls` that is not an array, or an entry
                    // that is not a function call, would parse as nothing
                    // or as an empty-named call.
                    s.wire_items |= tool_calls.is_some_and(|t| !t.is_array())
                        || arr(tool_calls).any(is_uncanonical_chat_tool_call);
                    // Structured reasoning: its text is read, a signed or
                    // encrypted payload is pinned, and a shape the parse
                    // cannot read would be lost.
                    s.wire_items |= is_uncanonical_chat_reasoning(m);
                    s.reasoning_ids |= has_pinned_chat_reasoning(m);
                    // The parser reads a message-level `refusal` on an
                    // assistant only, as a string; on any other role it
                    // is never read.
                    s.wire_items |= if role == Some("assistant") {
                        has_unread_source(m, "refusal")
                    } else {
                        has_words(m.get("refusal"))
                    };
                    ChatContent::Message
                };
                for part in arr(m.get("content")) {
                    s.wire_items |= is_uncanonical_chat_part(part, within)
                        || is_refusal_with_unread_text(part)
                        || has_unread_text(part);
                    s.system_images |= system && str_at(part, "type") == Some("image_url");
                    scan_chat_part(part, &mut s, nested);
                }
                // Images the router answered with, resent by a client that
                // appends the reply to its messages: no parse reads them.
                for image in arr(m.get("images")) {
                    let url = url_of(image.get("image_url"));
                    s.price(url.map(|u| Payload::url(u, pill_router_core::Modality::Image)));
                }
            }
            // A `tools` that is neither an array nor null holds nothing the
            // parser reads: default-deny marks it too. So do the legacy
            // `functions` (unless `[]`) and `function_call` (unless `auto`
            // or `none`), and the hosted web search's
            // `web_search_options`: the parser reads none of them, so a
            // translation would drop them.
            let tools = body.get("tools").filter(|t| !t.is_null());
            s.wire_tools = tools.is_some_and(|t| !t.is_array())
                || arr(tools).any(is_uncanonical_chat_tool)
                || body
                    .get("tool_choice")
                    .is_some_and(is_uncanonical_chat_tool_choice)
                || body
                    .get("functions")
                    .is_some_and(|f| !(f.is_null() || f.as_array().is_some_and(Vec::is_empty)))
                || body
                    .get("function_call")
                    .is_some_and(|c| !(c.is_null() || matches!(c.as_str(), Some("auto" | "none"))))
                || body.get("web_search_options").is_some_and(|w| !w.is_null());
        }
        ApiDialect::OpenaiResponses => {
            scan_instructions(body.get("instructions"), &mut s);
            for item in arr(body.get("input")) {
                scan_responses_item(item, &mut s);
            }
            if let Some(prompt) = stored_prompt(body.get("prompt")) {
                s.template = true;
                scan_prompt_variables(prompt, &mut s);
            }
            s.state = s.state_items || has_state_ref(|k| body.get(k));
            // A `tools` that is neither an array nor null holds nothing the
            // parser reads: default-deny marks it too.
            let tools = body.get("tools").filter(|t| !t.is_null());
            s.wire_tools = tools.is_some_and(|t| !t.is_array())
                || arr(tools).any(is_uncanonical_tool)
                || body
                    .get("tool_choice")
                    .is_some_and(is_uncanonical_tool_choice);
            s.muse = muse::is_muse_request(body);
            s.chat_tools = s.wire_tools && s.muse && muse::tools_translate(body);
        }
        ApiDialect::GeminiNative => {
            let contents = arr(body.get("contents")).chain(
                body.get("systemInstruction")
                    .or_else(|| body.get("system_instruction")),
            );
            for c in contents {
                for part in arr(c.get("parts")) {
                    scan_gemini_part(part, &mut s);
                }
            }
        }
    }
    s
}

fn arr(v: Option<&Value>) -> impl Iterator<Item = &Value> {
    v.and_then(Value::as_array).into_iter().flatten()
}

/// Nesting cap for `tool_result` content (a hostile body cannot recurse forever).
const MAX_MEDIA_DEPTH: usize = 4;

/// What an inline image, PDF, audio or video file counts as in a cost
/// estimate, in bytes of the body: 1,500 tokens, about one image. Any other
/// file counts as its decoded size.
pub const PRICED_FILE_BYTES: usize = 6_000;

/// The string in a media part's payload field, and what the part says of its
/// type.
#[derive(Clone, Copy)]
struct Payload<'a> {
    text: &'a str,
    /// A field for the file's own bytes: bare base64, or a `data:` URL. A
    /// URL field is inline only as a base64 `data:` URL.
    bare: bool,
    /// The kind the field itself is for; `File` when it takes any file.
    holds: pill_router_core::Modality,
    /// The media type declared beside the payload.
    mime: Option<&'a str>,
    /// The file's name.
    name: Option<&'a str>,
}

impl<'a> Payload<'a> {
    fn url(text: &'a str, holds: pill_router_core::Modality) -> Self {
        Self {
            text,
            bare: false,
            holds,
            mime: None,
            name: None,
        }
    }

    fn data(text: &'a str, holds: pill_router_core::Modality) -> Self {
        Self {
            bare: true,
            ..Self::url(text, holds)
        }
    }

    fn typed(self, mime: Option<&'a str>) -> Self {
        Self { mime, ..self }
    }

    fn named(self, name: Option<&'a str>) -> Self {
        Self { name, ..self }
    }

    /// Whether the file is an image, a PDF, audio or video, which cost about
    /// the same whatever their length: by its declared types (`url_type` is
    /// its `data:` URL's own), which must all be one of these, else its
    /// name's extension, else what its field is for. A type that says
    /// nothing of the bytes ([`media_wire::generic_type`]) is none declared.
    /// Not the routing kind, which reads an image in a file container as a
    /// `file` ([`never_image`]).
    fn is_media(&self, url_type: Option<&str>) -> bool {
        let mut declared = [url_type, self.mime]
            .into_iter()
            .flatten()
            .filter(|m| !media_wire::generic_type(m))
            .peekable();
        if declared.peek().is_some() {
            return declared.all(is_media_type);
        }
        let named = self.name.and_then(|n| priced_name_kind(n.trim()));
        named.unwrap_or(self.holds) != pill_router_core::Modality::File
    }
}

/// Whether a media type is an image, a PDF, audio or video. An SVG image is
/// text.
fn is_media_type(media_type: &str) -> bool {
    use pill_router_core::Modality;
    let m = crate::canonical::normalize_media_type(media_type);
    !m.starts_with("image/svg") && Modality::from_mime(&m) != Modality::File
}

/// The kind a file name's extension implies, for pricing alone: the image
/// types routing does not know by name ([`Modality::from_filename`]) are
/// images too.
///
/// [`Modality::from_filename`]: pill_router_core::Modality::from_filename
fn priced_name_kind(name: &str) -> Option<pill_router_core::Modality> {
    use pill_router_core::Modality;
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "avif" | "bmp" | "tif" | "tiff" => Some(Modality::Image),
        _ => Modality::from_filename(name),
    }
}

/// How much longer `payload` is than what its inline file counts as: at most
/// [`PRICED_FILE_BYTES`] for an image, PDF, audio or video
/// ([`Payload::is_media`]), else its decoded size. Only the encoded part
/// counts, and only when all of it is base64 (which may be wrapped into
/// lines): anything else in the field, such as text or a `data:` URL's own
/// parameters, is priced by its length.
fn file_excess(payload: Payload) -> u64 {
    let (url_type, data) = match crate::canonical::split_base64_url(payload.text) {
        Some((url_type, data)) => (Some(url_type), data),
        None if payload.bare => (None, payload.text.trim()),
        None => return 0,
    };
    let counted = if payload.is_media(url_type) {
        PRICED_FILE_BYTES as u64
    } else {
        b64_decoded_len(data)
    };
    let excess = (data.len() as u64).saturating_sub(counted);
    let base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=-_\r\n".contains(&b);
    if excess > 0 && data.bytes().all(base64) {
        excess
    } else {
        0
    }
}

impl MediaShape {
    fn add(&mut self, kind: pill_router_core::Modality, inline: Option<Payload>, nested: bool) {
        self.kinds.insert(kind);
        if nested {
            self.nested.insert(kind);
        }
        if let Some(payload) = inline {
            self.inline_bytes = self.inline_bytes.saturating_add(inline_len(payload.text));
        }
        self.price(inline);
    }

    /// Count `payload` toward [`Self::file_excess`] alone.
    fn price(&mut self, payload: Option<Payload>) {
        self.file_excess += payload.map_or(0, file_excess);
    }
}

/// The MIME type of a `data:` URL (its scheme in lower case, as sent), for
/// [`file_kind`].
fn data_url_mime(s: &str) -> Option<&str> {
    let (meta, _) = s.strip_prefix("data:")?.split_once(',')?;
    meta.split(';').next()
}

/// Decoded size of base64 text (whitespace and padding ignored).
fn b64_decoded_len(s: &str) -> u64 {
    crate::canonical::base64_decoded_len(s)
}

/// Decoded size of an inline payload: a `data:` URL or bare base64. A
/// remote URL carries nothing inline. Schemes match in any case and past
/// surrounding whitespace, as the parsers read them.
fn inline_len(data: &str) -> u64 {
    if let Some((meta, payload)) = crate::canonical::split_data_url(data) {
        let b64 = meta
            .split(';')
            .skip(1)
            .any(|p| p.trim().eq_ignore_ascii_case("base64"));
        return if b64 {
            b64_decoded_len(payload)
        } else {
            payload.len() as u64
        };
    }
    let url = data.trim();
    let remote = |scheme: &str| {
        url.get(..scheme.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
    };
    if remote("http://") || remote("https://") {
        return 0;
    }
    b64_decoded_len(data)
}

/// The media kind of a file part: the MIME type of its `data:` URL (or the
/// given one), else its file name's (or URL's) extension, else `file`.
fn file_kind(
    mime: Option<&str>,
    data: Option<&str>,
    names: &[Option<&str>],
) -> pill_router_core::Modality {
    use pill_router_core::Modality;
    let mime = mime
        .filter(|m| !m.trim().is_empty())
        .or_else(|| data.and_then(data_url_mime).filter(|m| !m.is_empty()));
    if let Some(m) = mime {
        return Modality::from_mime(m);
    }
    names
        .iter()
        .flatten()
        .find_map(|&n| Modality::from_filename(n.split(['?', '#']).next().unwrap_or(n)))
        .unwrap_or(Modality::File)
}

/// `kind`, except that an image stays `file`: a chat `file` / Responses
/// `input_file` container or an Anthropic `document` is never image media
/// (no wire keeps an image in such a container: only `image_url` /
/// `input_image` / `image` parts), so it is a file wherever it goes.
fn never_image(kind: pill_router_core::Modality) -> pill_router_core::Modality {
    use pill_router_core::Modality;
    match kind {
        Modality::Image => Modality::File,
        k => k,
    }
}

/// The media kind of a chat `file` / Responses `input_file` container:
/// [`file_kind`], except that an image-typed one stays `file`
/// ([`never_image`]).
fn file_container_kind(data: Option<&str>, names: &[Option<&str>]) -> pill_router_core::Modality {
    never_image(file_kind(None, data, names))
}

fn str_at<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

/// A URL given as a string or as `{"url": ...}`.
fn url_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(|u| u.as_str().or_else(|| str_at(u, "url")))
}

fn mime_of(v: &Value) -> Option<&str> {
    str_at(v, "mimeType").or_else(|| str_at(v, "mime_type"))
}

/// Scan Anthropic blocks: a message's content (`depth` 0,
/// [`AnthropicContent::Message`]), or content the parser flattens to text
/// (nested: `depth` above 0), which is a `tool_result`'s content or the
/// `system`, as `within` says (a message's `tool_result` blocks recurse as
/// [`AnthropicContent::ToolResult`]). A block off
/// [`is_uncanonical_anthropic_part`]'s allow-list for `within` marks
/// [`MediaShape::wire_items`], and a message's `redacted_thinking` with
/// data marks [`MediaShape::reasoning_ids`] ([`is_redacted_reasoning`]).
fn scan_anthropic(
    content: Option<&Value>,
    s: &mut MediaShape,
    depth: usize,
    within: AnthropicContent,
) {
    use pill_router_core::Modality;
    if depth > MAX_MEDIA_DEPTH {
        return;
    }
    let nested = depth > 0;
    for block in arr(content) {
        s.wire_items |= is_uncanonical_anthropic_part(block, within) || has_unread_text(block);
        s.reasoning_ids |= within == AnthropicContent::Message && is_redacted_reasoning(block);
        let src = block.get("source");
        let src_type = src.and_then(|x| str_at(x, "type"));
        let holds = match str_at(block, "type") {
            Some("image") => Modality::Image,
            _ => Modality::File,
        };
        let b64 = src
            .filter(|_| src_type == Some("base64"))
            .and_then(|x| anthropic_payload(x, holds));
        if src_type == Some("url") && matches!(str_at(block, "type"), Some("image" | "document")) {
            let url = src.and_then(|x| str_at(x, "url"));
            s.price(url.map(|u| Payload::url(u, holds)));
        }
        match str_at(block, "type") {
            Some("image") => {
                if src_type == Some("file") {
                    // An image by file id has no canonical form.
                    s.opaque = true;
                    s.file_ids.insert(FileProvider::Anthropic);
                }
                // Nor has one with no source, anywhere (message content
                // too): the parser has no image to lift or keep.
                s.opaque |= src.is_none_or(Value::is_null);
                // Nor one whose payload the parser reads (`data` for a
                // `base64` source, `url` for any other type but `file`) is
                // blank: it would send an empty image.
                if let Some(src) = src.filter(|x| !x.is_null() && src_type != Some("file")) {
                    let key = if src_type == Some("base64") {
                        "data"
                    } else {
                        "url"
                    };
                    s.opaque |= !has_words_str(str_at(src, key));
                }
                s.add(Modality::Image, b64, nested)
            }
            Some("document") => {
                let kind = match src_type {
                    // An image-typed document stays `file` ([`never_image`]).
                    Some("base64") => never_image(file_kind(
                        src.and_then(|x| str_at(x, "media_type")),
                        None,
                        &[],
                    )),
                    // URL documents are PDFs.
                    Some("url") => Modality::Pdf,
                    _ => Modality::File,
                };
                match src_type {
                    Some("file") => s.file_ids.insert(FileProvider::Anthropic),
                    Some("base64" | "url" | "text") => {}
                    // `content` (and any unknown source) has no canonical form.
                    _ => s.opaque = true,
                }
                // The images of a `content` document.
                for part in arr(src.and_then(|x| x.get("content"))) {
                    let image = part
                        .get("source")
                        .filter(|_| str_at(part, "type") == Some("image"))
                        .filter(|x| str_at(x, "type") == Some("base64"));
                    s.price(image.and_then(|x| anthropic_payload(x, Modality::Image)));
                }
                // A known source whose payload the parser cannot read.
                s.wire_items |= src.is_some_and(has_unread_document_source);
                s.add(kind, b64, nested);
            }
            Some("tool_result") => scan_anthropic(
                block.get("content"),
                s,
                depth + 1,
                AnthropicContent::ToolResult,
            ),
            // A message's `container_upload` names an Anthropic file by id
            // (W2-R4): pinned like any file id, so only a target that keeps
            // the client's file ids takes it (it marks `wire_items` too).
            Some("container_upload")
                if within == AnthropicContent::Message && str_at(block, "file_id").is_some() =>
            {
                s.file_ids.insert(FileProvider::Anthropic)
            }
            _ => {}
        }
    }
}

/// The payload of an Anthropic `base64` source, in a block that `holds` this
/// kind.
fn anthropic_payload(src: &Value, holds: pill_router_core::Modality) -> Option<Payload<'_>> {
    str_at(src, "data").map(|d| Payload::data(d, holds).typed(str_at(src, "media_type")))
}

/// Whether an Anthropic `document` block's `source` `src` is of a known
/// type whose payload the parser does not read: its payload key (`data`
/// for `text` and `base64`, `url` for `url`, `file_id` for `file`) is
/// present, not null and not a string ([`has_unread_source`]).
/// [`media_wire::parse_anthropic_document`] reads each as a string only,
/// so it marks [`MediaShape::wire_items`] wherever a document is scanned
/// (a message, a `tool_result`, the `system`) rather than lose it:
/// passthrough only. A missing, null or empty-string payload is not one.
fn has_unread_document_source(src: &Value) -> bool {
    let key = match str_at(src, "type") {
        Some("text" | "base64") => "data",
        Some("url") => "url",
        Some("file") => "file_id",
        _ => return false,
    };
    has_unread_source(src, key)
}

/// Whether `src` has key `key` present, not null and not a string, as
/// [`has_unread_text`] tests a text part's `text`.
fn has_unread_source(src: &Value, key: &str) -> bool {
    src.get(key)
        .is_some_and(|v| !(v.is_null() || v.is_string()))
}

/// Whether Responses `reasoning` input item `item` has words the parser
/// does not read (it keeps each `summary` element's `text` string, then
/// each `content` element's `text` string, as thinking): a `summary` or a
/// `content` that is present, not null and not an array, an element that
/// is not an object, or an element whose `text` is present, not null and
/// not a string ([`has_unread_source`]). An element with no or a null
/// `text` holds no words. Its `encrypted_content` is not looked at.
fn has_unread_reasoning_words(item: &Value) -> bool {
    if str_at(item, "type") != Some("reasoning") {
        return false;
    }
    ["summary", "content"]
        .iter()
        .any(|key| match item.get(*key) {
            None | Some(Value::Null) => false,
            Some(Value::Array(parts)) => parts
                .iter()
                .any(|p| !p.is_object() || has_unread_source(p, "text")),
            Some(_) => true,
        })
}

/// Scan a chat content part (user content, or nested in a `tool` or
/// `system` / `developer` message). A media part with no source the
/// parser can read (a blank `image_url` / `video_url` URL, a blank
/// `input_audio` `data`, a `file` whose picked source, `file_data` else
/// `file_id`, is blank) marks [`MediaShape::opaque`]: the parser would
/// send an empty one.
fn scan_chat_part(part: &Value, s: &mut MediaShape, nested: bool) {
    use pill_router_core::Modality;
    match str_at(part, "type") {
        Some(t @ ("image_url" | "video_url")) => {
            let url = url_of(part.get(t));
            s.opaque |= !has_words_str(url);
            let kind = if t == "image_url" {
                Modality::Image
            } else {
                Modality::Video
            };
            s.add(kind, url.map(|u| Payload::url(u, kind)), nested)
        }
        Some("input_audio") => {
            let data = part.get("input_audio").and_then(|a| str_at(a, "data"));
            // The parser would send empty base64 ([`media_wire`]).
            s.opaque |= !has_words_str(data);
            let audio = data.map(|d| Payload::data(d, Modality::Audio));
            s.add(Modality::Audio, audio, nested)
        }
        Some("file") => {
            let f = part.get("file").unwrap_or(&Value::Null);
            let data = str_at(f, "file_data");
            let id = str_at(f, "file_id");
            if !has_words_str(data) && id.is_some() {
                // A file id, beside a blank `file_data` too: a passthrough
                // target reads the file id.
                s.file_ids.insert(FileProvider::Openai);
            }
            // The parser reads `file_data` when present, else `file_id`:
            // when that source is blank or missing, the file has no
            // canonical form (even beside a usable `file_id`).
            s.opaque |= !has_words_str(data.or(id));
            let name = str_at(f, "filename");
            s.add(
                file_container_kind(data, &[name]),
                data.map(|d| Payload::data(d, Modality::File).named(name)),
                nested,
            );
        }
        _ => {}
    }
}

fn scan_responses_item(item: &Value, s: &mut MediaShape) {
    if is_state_item(item) {
        s.state_items = true;
        return;
    }
    s.wire_items |= is_uncanonical_item(item) || has_unread_reasoning_words(item);
    s.reasoning_ids |= is_reasoning_by_id(item);
    // An image generation call with its image: top-level image media,
    // parsed to a user image ([`media_wire::parse_image_generation_call`]).
    if let Some(result) = image_generation_result(item) {
        let kind = pill_router_core::Modality::Image;
        s.add(kind, Some(Payload::data(result, kind)), false);
    }
    // A bare part at the top level, a message's content (nested in a
    // `system` / `developer` message: the parser keeps only its text), or
    // a tool output's parts (nested).
    scan_responses_part(item, s, false);
    let system = matches!(str_at(item, "role"), Some("system" | "developer"));
    let item_type = item.get("type").filter(|t| !t.is_null()).map(Value::as_str);
    let message = matches!(item_type, None | Some(Some("message")));
    // The parse reads a message item's `content` only (the system text
    // too): a non-blank `text` of its own would be lost. A string role off
    // the allow-list would be read as `user` (a missing or non-string one
    // still is), and a `content` that is not a string, an array or null
    // holds nothing the parse reads.
    s.wire_items |= message
        && (has_words(item.get("text"))
            || str_at(item, "role").is_some_and(|r| !is_canonical_responses_role(r))
            || is_unreadable_content(item.get("content")));
    // A bare `input_text` with a non-string `text` (a type-less item is a
    // message, marked above).
    s.wire_items |= item_type == Some(Some("input_text")) && has_unread_text(item);
    for part in arr(item.get("content")) {
        s.wire_items |= message
            && (is_uncanonical_part(part)
                || is_refusal_with_unread_text(part)
                || has_unread_text(part));
        // The system text keeps no image: passthrough only.
        s.system_images |= system && str_at(part, "type") == Some("input_image");
        scan_responses_part(part, s, system);
    }
    let call_output = item_type == Some(Some("function_call_output"));
    for part in arr(item.get("output")) {
        // The tool result keeps only the text of its parts.
        s.wire_items |= call_output && (is_uncanonical_output_part(part) || has_unread_text(part));
        scan_responses_part(part, s, true);
    }
    // A computer tool's screenshot: a lone part, not a list.
    if let Some(shot) = item.get("output")
        && str_at(shot, "type") == Some("computer_screenshot")
    {
        let url = url_of(shot.get("image_url"));
        s.price(url.map(|u| Payload::url(u, pill_router_core::Modality::Image)));
    }
}

/// A Responses request's stored prompt: its `prompt` field unless absent
/// or null (a null one is no template, and is dropped like any null). The
/// one test [`scan_media`], [`build_request`] and the ACP harness share.
pub(crate) fn stored_prompt(prompt: Option<&Value>) -> Option<&Value> {
    prompt.filter(|p| !p.is_null())
}

/// Whether parsed request `req` holds a Responses stored prompt
/// ([`stored_prompt`]), which no wire but Responses has a form for: a
/// build for another wire ([`build_request`]) or an ACP harness refuses it
/// with [`STORED_PROMPT_RESPONSES_ONLY`] rather than drop it.
pub fn has_stored_prompt(req: &CanonicalRequest) -> bool {
    req.origin == Some(ApiDialect::OpenaiResponses)
        && stored_prompt(req.extra.get("prompt")).is_some()
}

/// The refusal of a stored prompt off the Responses wire ([`has_stored_prompt`]).
pub const STORED_PROMPT_RESPONSES_ONLY: &str =
    "a stored prompt (`prompt`) can only be sent on the OpenAI Responses wire";

/// The Responses fields that point at conversation state the upstream
/// stored: earlier turns it replays. No other wire has a form for them.
pub const STATE_REF_FIELDS: [&str; 2] = ["previous_response_id", "conversation"];

/// Whether a Responses body (its fields through `get`) refers to stored
/// conversation state: a [`STATE_REF_FIELDS`] field that is present and
/// not null (a null one refers to nothing, like a null `prompt`). The one
/// test [`scan_media`] and [`has_state_refs`] share.
fn has_state_ref<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> bool {
    STATE_REF_FIELDS
        .iter()
        .any(|k| get(k).is_some_and(|v| !v.is_null()))
}

/// Whether Responses input item `item` points at state the upstream
/// stored, which no canonical form holds (the parser drops it, so every
/// translation and every rebuild would lose it):
///
/// - an `item_reference` (or an item with no `type`, `role` or `content`
///   but an `id`: the API's type-less item reference);
/// - an `image_generation_call` with an `id` and no `result` (a null one
///   counts as none): the image is the stored one. With its `result` (the
///   router's own output shape, [`image_generation_result`]) it is not
///   one: it is image media. With an empty, whitespace or non-string
///   `result` (Codex CLI blanks the image when it switches to a model
///   without image input, and keeps the `id`) it is not one either: it is
///   an item with no canonical form ([`is_uncanonical_item`]), passthrough
///   only.
///
/// A `reasoning` item by `id` is not one: see [`is_reasoning_by_id`].
/// The one test [`scan_media`] marks [`MediaShape::state_items`] by.
pub(crate) fn is_state_item(item: &Value) -> bool {
    let has = |k: &str| present(item, k);
    match item.get("type").filter(|t| !t.is_null()) {
        Some(t) => match t.as_str() {
            Some("item_reference") => true,
            Some("image_generation_call") => has("id") && !has("result"),
            _ => false,
        },
        None => has("id") && !has("role") && !has("content"),
    }
}

/// The image of Responses input item `item` when it is an
/// `image_generation_call` with a non-empty string `result` (the router's
/// own output shape, resent by a client that appends the output to its
/// input): the base64 image. The scan counts it as top-level image media
/// and the parser gives it a canonical form, a user image.
pub(crate) fn image_generation_result(item: &Value) -> Option<&str> {
    (str_at(item, "type") == Some("image_generation_call"))
        .then(|| str_at(item, "result"))
        .flatten()
        .filter(|r| !r.trim().is_empty())
}

/// Whether Responses input item `item` has no canonical form: a default-deny
/// allow-list, so every type the parser does not map is one, today's
/// (`custom_tool_call` / `_output`, `local_shell_call` / `_output`,
/// `web_search_call`, `file_search_call`, `computer_call` / `_output`,
/// `code_interpreter_call`, `shell_call` / `_output`, `apply_patch_call` /
/// `_output`, `mcp_*`, `compaction`, ...) and any future one. A
/// non-string `type` is one too. The types with a canonical form are
/// `message` (and the type-less item), `reasoning`, `function_call`,
/// `function_call_output`, an `image_generation_call` with its `result`,
/// and the bare content parts `input_text`, `input_image`, `input_file`
/// and `input_audio`, whose handling this does not change. The state items
/// [`is_state_item`] pins (an `item_reference`, an `image_generation_call`
/// with an `id` and a null or missing `result`) are counted on their own.
/// An `image_generation_call` with an empty, whitespace or non-string
/// `result` is one. The one test [`scan_media`] marks
/// [`MediaShape::wire_items`] by: passthrough only, never dropped.
pub(crate) fn is_uncanonical_item(item: &Value) -> bool {
    let Some(t) = item.get("type").filter(|t| !t.is_null()) else {
        return false;
    };
    match t.as_str() {
        None => true,
        Some(
            "message"
            | "reasoning"
            | "function_call"
            | "function_call_output"
            | "item_reference"
            // Bare top-level content parts: user content, in place.
            | "input_text"
            | "input_image"
            | "input_file"
            | "input_audio",
        ) => false,
        Some("image_generation_call") => {
            image_generation_result(item).is_none() && !is_state_item(item)
        }
        Some(_) => true,
    }
}

/// Whether part `part` of a Responses `message` item's `content` array has
/// no canonical form: a default-deny allow-list, as [`is_uncanonical_item`].
/// The part types with one are `input_text`, `output_text`, `text`,
/// `refusal` (assistant text), `input_image`, `input_file` and
/// `input_audio`; any other string `type` (`output_audio`, any future one)
/// is one, and so is a non-string `type`. The parser drops it (a `system` /
/// `developer` message keeps only its text), so it reaches a passthrough
/// target only, in a message of any role. A part with no `type` (or a null
/// one) and a bare string are not: the parser reads its string `text`, or
/// the string itself, as text in place ([`untyped_text`]; a non-string
/// `text` marks by [`has_unread_text`]). The part-type test
/// [`scan_media`] marks [`MediaShape::wire_items`] by for message content;
/// tool output parts have their own, [`is_uncanonical_output_part`].
pub(crate) fn is_uncanonical_part(part: &Value) -> bool {
    let Some(t) = part.get("type").filter(|t| !t.is_null()) else {
        return false;
    };
    !matches!(
        t.as_str(),
        Some(
            "input_text"
                | "output_text"
                | "text"
                | "refusal"
                | "input_image"
                | "input_file"
                | "input_audio"
        )
    )
}

/// Whether part `part` of a Responses `function_call_output`'s `output`
/// array has no canonical form: a default-deny allow-list, as
/// [`is_uncanonical_part`] but without `refusal`. The tool result keeps
/// only the `text` of its parts, so the part types not marked are
/// `input_text`, `output_text`, `text`, `input_image`, `input_file` and
/// `input_audio` (known media there keep their handling: nested). Any
/// other string `type` (`refusal`, whose words are not in `text`,
/// `output_audio`, any future one) is one, and so is a non-string `type`:
/// passthrough only. A part with no `type` (or a null one), and a bare
/// string, are not: the tool result reads its string `text`, or the string
/// itself, as text (a non-string `text` marks by [`has_unread_text`]). The
/// part-type test [`scan_media`] marks [`MediaShape::wire_items`] by for
/// tool output parts.
pub(crate) fn is_uncanonical_output_part(part: &Value) -> bool {
    let Some(t) = part.get("type").filter(|t| !t.is_null()) else {
        return false;
    };
    !matches!(
        t.as_str(),
        Some("input_text" | "output_text" | "text" | "input_image" | "input_file" | "input_audio")
    )
}

/// Whether entry `tool` of a Responses request's `tools` array has no
/// canonical form: a default-deny allow-list, as [`is_uncanonical_item`].
/// Only a `{"type": "function"}` entry with a string `name` has one (the
/// parser's [`crate::canonical::CanonTool`]); every other entry is one: a
/// `custom` tool (freeform or grammar, such as `apply_patch` or `exec`),
/// the hosted `web_search` / `web_search_preview*`, `local_shell`,
/// `shell`, `apply_patch`, `mcp`, `image_generation`, `file_search`,
/// `code_interpreter` and `computer_use_preview`, any future type, a
/// non-string or missing `type`, an entry that is not an object, and a
/// `function` with no string `name`. The parser drops them; the one test
/// [`scan_media`] marks [`MediaShape::wire_tools`] by.
pub(crate) fn is_uncanonical_tool(tool: &Value) -> bool {
    !(str_at(tool, "type") == Some("function") && str_at(tool, "name").is_some())
}

/// Whether entry `tool` of an Anthropic request's `tools` array has no
/// canonical form: a default-deny allow-list, as [`is_uncanonical_tool`].
/// Only an object whose `type` is missing, null or `"custom"` and which
/// has a string `name` has one (a client tool with an `input_schema`, the
/// parser's [`crate::canonical::CanonTool`]); every other entry is one:
/// the server tools (`web_search_*`, `web_fetch_*`, `code_execution_*`,
/// `tool_search_tool_*`, `mcp_toolset`), the Anthropic-schema client tools
/// (`bash_*`, `text_editor_*`, `computer_*`, `memory_*`), any future type,
/// a non-string `type`, an entry that is not an object, and one with no
/// string `name`. A translation would declare them as plain functions the
/// target cannot run; one test [`scan_media`] marks
/// [`MediaShape::wire_tools`] by.
pub(crate) fn is_uncanonical_anthropic_tool(tool: &Value) -> bool {
    let typed = tool.get("type").is_some_and(|t| !t.is_null());
    !(tool.is_object()
        && (!typed || str_at(tool, "type") == Some("custom"))
        && str_at(tool, "name").is_some())
}

/// Whether an Anthropic request's top-level `mcp_servers` declares MCP
/// servers (the MCP connector), which no other wire has a form for: a
/// non-empty array, or any other non-null value that is not an array. Null,
/// `[]` and a missing key do not. The other test [`scan_media`] marks
/// [`MediaShape::wire_tools`] by for an Anthropic client.
pub(crate) fn declares_mcp_servers(servers: Option<&Value>) -> bool {
    match servers {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(_) => true,
    }
}

/// Whether a Responses request's `tool_choice` has no canonical form: a
/// default-deny allow-list, as [`is_uncanonical_tool`]. The strings
/// `auto`, `none` and `required`, null, and a function choice naming its
/// tool by a string in one of two shapes, each alone,
/// `{"type": "function", "name": <string>}` or the chat shape
/// `{"type": "function", "function": {"name": <string>}}` (both read by
/// the parser, [`openai_choice_name`]), have one; every other value is
/// one: `allowed_tools` (the parser would widen it to `auto`), `custom`,
/// `mcp` and the hosted tool types, an unknown string, a function choice
/// whose name the parser reads is not a string, one holding both a `name`
/// and a `function` key (the Responses wire reads `name`, the parser
/// `function.name` first, so the two could force different tools), and
/// any other JSON value. The other test [`scan_media`] marks
/// [`MediaShape::wire_tools`] by.
pub(crate) fn is_uncanonical_tool_choice(choice: &Value) -> bool {
    match choice {
        Value::Null => false,
        Value::String(s) => !matches!(s.as_str(), "auto" | "none" | "required"),
        Value::Object(o) => {
            // The Responses wire reads `name`, the parser `function.name`
            // first: holding both keys, the two may name different tools.
            let both = o.contains_key("name") && o.contains_key("function");
            !(str_at(choice, "type") == Some("function")
                && !both
                && openai_choice_name(choice).is_some_and(Value::is_string))
        }
        _ => true,
    }
}

/// Whether entry `tool` of a chat request's `tools` array has no canonical
/// form: a default-deny allow-list, as [`is_uncanonical_tool`]. Only an
/// object whose `type` is missing, null or `"function"` and whose
/// `function` is an object with a string `name` has one (the parser's
/// [`crate::canonical::CanonTool`]); every other entry is one: a `custom`
/// tool (freeform or grammar), any hosted or future type, a non-string
/// `type`, an entry that is not an object, a `function` that is not an
/// object, and a `function` with no string `name`. The parser drops them
/// (or would read a typed one as a plain function); one test
/// [`scan_media`] marks [`MediaShape::wire_tools`] by for a chat client.
pub(crate) fn is_uncanonical_chat_tool(tool: &Value) -> bool {
    let typed = tool.get("type").is_some_and(|t| !t.is_null());
    !(tool.is_object()
        && (!typed || str_at(tool, "type") == Some("function"))
        && tool
            .get("function")
            .is_some_and(|f| f.is_object() && str_at(f, "name").is_some()))
}

/// Whether entry `tc` of a chat message's `tool_calls` array has no
/// canonical form: a default-deny allow-list, as [`is_uncanonical_chat_tool`].
/// Only an object whose `type` is missing, null or `"function"`, whose
/// `function` is an object with a string `name`, and whose
/// `function.arguments` is missing, null or a string has one (the parser's
/// [`crate::canonical::ContentPart::ToolUse`]); every other entry is one: a
/// `custom` call, any other or non-string `type`, an entry that is not an
/// object, a missing or non-object `function`, a non-string `name`, and an
/// `arguments` that is an object, a number or any other non-string value.
/// The parser would read them as an empty-named call or with `{}` input;
/// [`scan_media`] marks [`MediaShape::wire_items`] by it for a chat client.
pub(crate) fn is_uncanonical_chat_tool_call(tc: &Value) -> bool {
    let typed = tc.get("type").is_some_and(|t| !t.is_null());
    !(tc.is_object()
        && (!typed || str_at(tc, "type") == Some("function"))
        && tc.get("function").is_some_and(|f| {
            f.is_object()
                && str_at(f, "name").is_some()
                && f.get("arguments")
                    .is_none_or(|a| a.is_null() || a.is_string())
        }))
}

/// Whether `v` is present and neither null nor `[]` (any other value, an
/// object or a string too, counts).
fn is_non_empty_list(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)))
}

/// Whether a chat `user` / `assistant` message `m` (or one with a missing or
/// non-string role) holds structured reasoning the parse cannot read: a
/// default-deny allow-list, as [`is_uncanonical_chat_tool_call`]. The parse
/// reads the text of `reasoning_text`, of `reasoning_details` entries
/// (`text`, else `summary`) and of `thinking_blocks` entries of type
/// `thinking`; [`has_pinned_chat_reasoning`] pins their signed or encrypted
/// payloads. Every other shape is one:
///
/// - a `reasoning_details` or `thinking_blocks` that is present and not an
///   array, or an entry of either that is not an object;
/// - a `reasoning_details` entry whose `type` is not `reasoning.text`,
///   `reasoning.summary` or `reasoning.encrypted` (missing, null and
///   non-string count), or whose `text`, `summary`, `data` or `signature`
///   is present, not null and not a string ([`has_unread_source`]);
///   OpenRouter's `reasoning.server_tool_call` (a server-tool record with
///   no canonical form) is one, as an Anthropic server-tool block other
///   than web search ([`is_web_search_block`]) is;
/// - a `thinking_blocks` entry whose `type` is not `thinking` or
///   `redacted_thinking`, or whose `thinking`, `signature` or `data` is
///   present, not null and not a string;
/// - a `reasoning_text` or `reasoning_opaque` that is present, not null and
///   not a string.
///
/// Entry metadata (`id`, `index`, `format`) is neither read nor marked.
/// [`scan_media`] marks [`MediaShape::wire_items`] by it for a chat client.
pub(crate) fn is_uncanonical_chat_reasoning(m: &Value) -> bool {
    let unread = |key: &str, types: &[&str], fields: &[&str]| {
        let list = m.get(key).filter(|v| !v.is_null());
        list.is_some_and(|v| !v.is_array())
            || arr(list).any(|e| {
                !e.is_object()
                    || str_at(e, "type").is_none_or(|t| !types.contains(&t))
                    || fields.iter().any(|f| has_unread_source(e, f))
            })
    };
    unread(
        "reasoning_details",
        &["reasoning.text", "reasoning.summary", "reasoning.encrypted"],
        &["text", "summary", "data", "signature"],
    ) || unread(
        "thinking_blocks",
        &["thinking", "redacted_thinking"],
        &["thinking", "signature", "data"],
    ) || has_unread_source(m, "reasoning_text")
        || has_unread_source(m, "reasoning_opaque")
}

/// Whether a chat `user` / `assistant` message `m` (or one with a missing
/// or non-string role) holds reasoning the parse has no form for, a signed
/// or encrypted payload, which marks [`MediaShape::reasoning_ids`] as an
/// Anthropic `redacted_thinking` does ([`is_redacted_reasoning`]): a
/// `reasoning_details` entry with a non-empty string `data` or `signature`
/// (a Gemini `format` too: its thought signature is what a same-wire
/// upstream needs), a `thinking_blocks` entry of type `thinking` with a
/// non-empty string `signature` or a `redacted_thinking` with a non-empty
/// string `data`, or a non-empty string `reasoning_opaque`. The parse reads
/// the text beside it, never the payload (a chat request's thinking is
/// never signed). Its target rule is [`crate::media::reasoning_ids_ok`].
pub(crate) fn has_pinned_chat_reasoning(m: &Value) -> bool {
    let filled = |e: &Value, k: &str| str_at(e, k).is_some_and(|v| !v.is_empty());
    arr(m.get("reasoning_details")).any(|e| filled(e, "data") || filled(e, "signature"))
        || arr(m.get("thinking_blocks")).any(|b| {
            (str_at(b, "type") == Some("thinking") && filled(b, "signature"))
                || is_redacted_reasoning(b)
        })
        || filled(m, "reasoning_opaque")
}

/// Whether a chat request's `tool_choice` has no canonical form: a
/// default-deny allow-list, as [`is_uncanonical_tool`]. Null, the strings
/// `auto`, `none` and `required`, and a `{"type": "function"}` choice whose
/// name the parser reads ([`openai_choice_name`]: `function.name`, else a
/// top-level `name`) is a string, `{"type": "function", "function":
/// {"name": <string>}}` or `{"type": "function", "name": <string>}`, have
/// one ([`tool_choice_from_openai`] reads them); every other value is one:
/// `allowed_tools` (the parser would widen it to `auto`), `custom`, any
/// other type or none, an unknown string, a function choice whose name the
/// parser reads is not a string, and any other JSON value. Another test
/// [`scan_media`] marks [`MediaShape::wire_tools`] by for a chat client.
pub(crate) fn is_uncanonical_chat_tool_choice(choice: &Value) -> bool {
    match choice {
        Value::Null => false,
        Value::String(s) => !matches!(s.as_str(), "auto" | "none" | "required"),
        Value::Object(_) => {
            !(str_at(choice, "type") == Some("function")
                && openai_choice_name(choice).is_some_and(Value::is_string))
        }
        _ => true,
    }
}

/// Whether string `role` of a chat message has a canonical form: `system`,
/// `developer`, `user`, `assistant` or `tool`. Any other string (legacy
/// `function`, an unknown or future role) marks [`MediaShape::wire_items`]
/// in [`scan_media`] (default-deny): the parser reads such a message as a
/// `user` one, which would change what it says. A missing or non-string
/// `role` is not tested here (still read as `user`).
pub(crate) fn is_canonical_chat_role(role: &str) -> bool {
    matches!(role, "system" | "developer" | "user" | "assistant" | "tool")
}

/// Whether string `role` of a Responses message item in `input` (typed
/// `message`, or type-less and no state item) has a canonical form:
/// `user`, `assistant`, `system` or `developer`. Any other string marks
/// [`MediaShape::wire_items`] in [`scan_media`] (default-deny), as
/// [`is_canonical_chat_role`]: the parser reads such an item as a `user`
/// one. A missing or non-string `role` is not tested here (still read as
/// `user`).
pub(crate) fn is_canonical_responses_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "system" | "developer")
}

/// Whether string `role` of an Anthropic message has a canonical form:
/// `user` or `assistant`. Any other string (`system`, `tool`, an unknown
/// or future role) marks [`MediaShape::wire_items`] in [`scan_media`]
/// (default-deny), as [`is_canonical_chat_role`]: the parser reads such a
/// message as a `user` one. A missing or non-string `role` is not tested
/// here (still read as `user`).
pub(crate) fn is_canonical_anthropic_role(role: &str) -> bool {
    matches!(role, "user" | "assistant")
}

/// Which chat message content a part is in ([`is_uncanonical_chat_part`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ChatContent {
    /// A `user` or `assistant` message's `content` (and that of a message
    /// the parser reads as `user`: one with a missing or non-string
    /// `role`; a string role off [`is_canonical_chat_role`]'s list is read
    /// as `user` too, but marks the request passthrough only): the parser
    /// keeps each part it has a form for.
    Message,
    /// A `tool`, `system` or `developer` message's `content`: the parser
    /// keeps only its text (a tool result's image is lifted,
    /// [`MediaShape::nested`]).
    Flattened,
}

/// Whether part `part` of a chat message's `content` array (`within`
/// says which) has no canonical form: a default-deny allow-list, as
/// [`is_uncanonical_output_part`]. The part types not marked are `text`,
/// `image_url`, `input_audio`, `file` and `video_url` (known media keep
/// their handling: nested in flattened content, and
/// [`MediaShape::system_images`]), and in a `user` or `assistant`
/// message, `refusal` too (its text, as sent). Any other string `type`
/// (`refusal` in flattened content, whose words are not in `text`, any
/// future one) is one, and so is a non-string `type`: passthrough only. A
/// part with no `type` (or a null one) and a bare string part are not:
/// the parser reads its string `text`, or the string itself, as text
/// ([`untyped_text`]; a non-string `text` marks by [`has_unread_text`]),
/// and one with no `text`, or a null one, carries nothing. The part-type
/// test [`scan_media`] marks [`MediaShape::wire_items`] by for chat parts
/// (a `user` or `assistant` `content` that is not a string, an array or
/// null marks it too).
pub(crate) fn is_uncanonical_chat_part(part: &Value, within: ChatContent) -> bool {
    let Some(t) = part.get("type").filter(|t| !t.is_null()) else {
        return false;
    };
    match t.as_str() {
        Some("text" | "image_url" | "input_audio" | "file" | "video_url") => false,
        Some("refusal") => within == ChatContent::Flattened,
        _ => true,
    }
}

/// The text of a type-less content part (no `type`, or a null one) with a
/// string `text`, or of a bare string part: chat `user` / `assistant`
/// content, Responses `user` / `assistant` message content and Anthropic
/// message content read it as a text part, in place.
/// `None` for anything else (a part with a `type`, a type-less one with no
/// string `text`, a number, ...).
pub(crate) fn untyped_text(part: &Value) -> Option<&str> {
    if let Some(s) = part.as_str() {
        return Some(s);
    }
    if part.get("type").is_some_and(|t| !t.is_null()) {
        return None;
    }
    str_at(part, "text")
}

/// Whether a message's `content` is a value the parsers read nothing from
/// (an object, a number, a bool): not a string, an array or null (or
/// missing). Chat `user` / `assistant` content, Anthropic message content
/// and a Responses message item's content (in `input`, of any role, and in
/// a non-string `instructions`) so mark [`MediaShape::wire_items`].
fn is_unreadable_content(content: Option<&Value>) -> bool {
    content.is_some_and(|c| !(c.is_string() || c.is_array() || c.is_null()))
}

/// Which Anthropic content a block is in ([`is_uncanonical_anthropic_part`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AnthropicContent {
    /// A message's `content`: the parser keeps each block it has a form
    /// for.
    Message,
    /// A `tool_result`'s `content`, which the parser flattens to text.
    ToolResult,
    /// The top-level `system`, which the parser flattens to text.
    System,
}

/// Whether Anthropic block `block` (of a message's `content`, a
/// `tool_result`'s `content` or the top-level `system` array, as `within`
/// says) has no canonical form: a default-deny allow-list, as
/// [`is_uncanonical_output_part`].
///
/// - In a message: `text`, `image`, `document`, `thinking`, `tool_use` and
///   `tool_result` are translated, server-side web search
///   ([`is_web_search_block`]) is translated as text, and
///   `redacted_thinking` is reasoning, never marked here (a non-empty
///   `data` marks [`MediaShape::reasoning_ids`] instead). Every other type
///   is one: the rest of [`ANTHROPIC_OPAQUE_BLOCKS`] (a `server_tool_use`
///   with any other or a non-string `name`, web fetch, tool search, MCP,
///   code execution, `compaction`: model output with no neutral form),
///   `container_upload`, `search_result`, `tool_reference`, any future
///   one.
/// - In a `tool_result` or the `system`, the parser keeps only the `text`
///   of the blocks (a tool result's image is lifted,
///   [`MediaShape::nested`]): `text`, `image` and `document` are not
///   marked (known media keep their handling), and in a `tool_result`,
///   `tool_reference` neither, since a translation or a rebuild drops it
///   as redundant (each carries the client's full `tools`, `defer_loading`
///   ones included and declared up front: the Anthropic tool parse filters
///   none, and a same-origin rebuild removes each tool's own
///   `defer_loading`, [`build_request`]). Any other type
///   (`search_result`, whose words are not in a top-level `text`, a
///   `tool_reference` in the `system`, a nested `tool_result`, any future
///   one) is one.
///
/// A non-string `type` is one anywhere: passthrough only. A block with no
/// `type` (or a null one) and a bare string are not: a message reads its
/// string `text`, or the string itself, as text ([`untyped_text`]), as a
/// flattened one does (a non-string `text` marks by [`has_unread_text`]),
/// and one with no `text`, or a null one, carries nothing. The block-type
/// test [`scan_media`] marks [`MediaShape::wire_items`] by for Anthropic
/// blocks (a message `content` that is not a string, an array or null
/// marks it too).
pub(crate) fn is_uncanonical_anthropic_part(block: &Value, within: AnthropicContent) -> bool {
    let Some(t) = block.get("type").filter(|t| !t.is_null()) else {
        return false;
    };
    if within == AnthropicContent::Message && is_web_search_block(block) {
        return false;
    }
    let translated = matches!(
        (t.as_str(), within),
        (Some("text" | "image" | "document"), _)
            | (
                Some("thinking" | "redacted_thinking" | "tool_use" | "tool_result"),
                AnthropicContent::Message,
            )
            | (Some("tool_reference"), AnthropicContent::ToolResult)
    );
    !translated
}

/// Whether Anthropic block `block` is server-side web search: a
/// `server_tool_use` whose `name` is the string `"web_search"`, or a
/// `web_search_tool_result` (an error result, whose `content` is a
/// `web_search_tool_result_error` object, included). In a message's
/// `content` the request parse translates each as one text part in place,
/// the block's own JSON (without any `encrypted_*` or `cache_control`
/// key) with no words added (the Anthropic `render_server_block`), so it
/// is not marked ([`is_uncanonical_anthropic_part`]); but in the
/// request's last message, when it is an `assistant` one (a paused
/// server-tool loop), [`scan_media`] marks it: only the API that issued
/// the loop can resume it. Every other server-tool block
/// (web fetch, whose results hold whole documents, MCP, code execution,
/// tool search, `compaction`, a `server_tool_use` with any other or a
/// non-string `name`) stays passthrough only. Only the request side: a
/// response's blocks are decoded as before.
pub(crate) fn is_web_search_block(block: &Value) -> bool {
    match str_at(block, "type") {
        Some("server_tool_use") => str_at(block, "name") == Some("web_search"),
        Some("web_search_tool_result") => true,
        _ => false,
    }
}

/// Server-side, MCP, code execution and compaction blocks: real model
/// output with no neutral form. Passthrough forwards them as they are; in
/// a request they are passthrough only ([`is_uncanonical_anthropic_part`]),
/// but for server-side web search, translated as text
/// ([`is_web_search_block`]).
pub(crate) const ANTHROPIC_OPAQUE_BLOCKS: [&str; 10] = [
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "tool_search_tool_result",
    "mcp_tool_use",
    "mcp_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "compaction",
];

/// Whether Anthropic block `block` is a `redacted_thinking` with a
/// non-empty string `data`: reasoning the parse has no form for, which
/// marks [`MediaShape::reasoning_ids`]. An empty or missing `data` carries
/// nothing.
pub(crate) fn is_redacted_reasoning(block: &Value) -> bool {
    str_at(block, "type") == Some("redacted_thinking")
        && str_at(block, "data").is_some_and(|d| !d.is_empty())
}

/// What one element of a non-string Responses `instructions` is (an
/// object `instructions` is one element; an array's every value is one).
/// A non-string `instructions` is leading `developer` content.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Instruction<'v> {
    /// A bare string, or a content part on [`is_uncanonical_part`]'s
    /// allow-list (`input_text`, `output_text`, `text`, `refusal`,
    /// `input_image`, `input_file`, `input_audio`), or a type-less object
    /// with a `text` (and no `role` or `content`).
    Part(&'v Value),
    /// A message item (`type: message`, or a type-less object with a
    /// `role` or `content`) that is all text ([`is_text_message`]): its
    /// `content` counts as parts, every one a text part.
    TextMessage(&'v Value),
    /// Any other message item: its `content` counts as parts, and at least
    /// one is not a text part ([`is_text_part`]: an image, an
    /// `input_file`, an unknown part, a type-less part with no `text`, ...),
    /// or the item has a `text` of its own ([`is_text_message`]).
    Message(&'v Value),
    /// Anything else: a non-message item (`function_call`, ...), a part
    /// type off the allow-list, a non-string `type`, or a value that is
    /// not a string or an object (a number, a bool, null, an array).
    Other(&'v Value),
}

/// The elements of a non-string Responses `instructions` (each classified
/// by [`instruction_element`]): an array's values, or an object as a
/// one-element array. A string, null, missing or scalar `instructions`
/// has none.
pub(crate) fn instruction_elements(instructions: Option<&Value>) -> &[Value] {
    match instructions {
        Some(Value::Array(items)) => items,
        Some(v @ Value::Object(_)) => std::slice::from_ref(v),
        _ => &[],
    }
}

/// Classify element `el` of a non-string `instructions` ([`Instruction`]).
/// The one rule the parser's system text, [`scan_media`] and the Codex
/// HTTP OAuth normalize read.
pub(crate) fn instruction_element(el: &Value) -> Instruction<'_> {
    let Some(obj) = el.as_object() else {
        return if el.is_string() {
            Instruction::Part(el)
        } else {
            Instruction::Other(el)
        };
    };
    let message = || {
        if is_text_message(el) {
            Instruction::TextMessage(el)
        } else {
            Instruction::Message(el)
        }
    };
    match obj.get("type").filter(|t| !t.is_null()) {
        Some(t) if t.as_str() == Some("message") => message(),
        Some(_) if !is_uncanonical_part(el) => Instruction::Part(el),
        Some(_) => Instruction::Other(el),
        None if present(el, "role") || present(el, "content") => message(),
        None if present(el, "text") => Instruction::Part(el),
        None => Instruction::Other(el),
    }
}

/// Whether part `p` of a non-string `instructions` (an element, or a
/// message item's content part) is text and nothing else (A4), with words
/// the system text reads (`system_part_text` in the Responses parser): a
/// bare string, a `refusal` part with a non-blank string `refusal`
/// ([`refusal_text`]) and no non-blank `text`, an `input_text`,
/// `output_text` or `text` part with a string `text`, or a type-less (or
/// null-type) part with a string `text`. Every other part (an image, an
/// `input_file` or `input_audio`, an unknown part, a `refusal` part with
/// words in a `text` ([`is_refusal_with_unread_text`]) or none in its
/// `refusal`, a text part with a non-string `text` ([`has_unread_text`]),
/// a type-less part with no string `text`) is not, so the Codex HTTP OAuth
/// normalize keeps it as sent rather than fold it into the text, where it
/// would be lost.
pub(crate) fn is_text_part(p: &Value) -> bool {
    if p.is_string() {
        return true;
    }
    if !p.is_object() {
        return false;
    }
    let text = || p.get("text").is_some_and(Value::is_string);
    match p.get("type").filter(|t| !t.is_null()) {
        Some(t) => match t.as_str() {
            Some("refusal") => refusal_text(p).is_some() && !is_refusal_with_unread_text(p),
            Some("input_text" | "output_text" | "text") => text(),
            _ => false,
        },
        None => text(),
    }
}

/// Whether message item `m` of a non-string `instructions` is all text:
/// its `content` is a string, null or missing, or an array whose every
/// part is a text part ([`is_text_part`]). Any other `content` (an object,
/// a number, ...) is not, and nor is an item with a `text` of its own
/// (such as `{"role": "developer", "text": "X"}`): the system text reads
/// a message's `content` only, so folding it would lose those words.
/// Classified once here ([`Instruction::TextMessage`]): the Codex HTTP
/// OAuth normalize folds an all-text item into `instructions` only, and
/// prepends any other as sent, never both.
pub(crate) fn is_text_message(m: &Value) -> bool {
    if present(m, "text") {
        return false;
    }
    match m.get("content") {
        None | Some(Value::Null | Value::String(_)) => true,
        Some(Value::Array(parts)) => parts.iter().all(is_text_part),
        Some(_) => false,
    }
}

/// Scan a Responses `instructions` as a system message's content: a
/// string, null or missing one holds nothing; a number or bool marks
/// [`MediaShape::wire_items`] (the parser has no form for it); an array or
/// object holds elements ([`instruction_element`]) whose parts, a message
/// item's content parts included, are scanned as system content (nested;
/// an image marks [`MediaShape::system_images`]; a part off the allow-list,
/// a `refusal` part with a non-blank `text`
/// ([`is_refusal_with_unread_text`]) or a text part with a non-string
/// `text` ([`has_unread_text`]) marks [`MediaShape::wire_items`]), a
/// message item with a non-blank `text` of its own or a `content` that is
/// not a string, an array or null marks [`MediaShape::wire_items`] (the
/// system text reads a message item's `content` only, as
/// [`is_text_message`] says, and reads no words from such a `content`),
/// and any other element marks [`MediaShape::wire_items`].
fn scan_instructions(instructions: Option<&Value>, s: &mut MediaShape) {
    if matches!(instructions, Some(Value::Number(_) | Value::Bool(_))) {
        s.wire_items = true;
        return;
    }
    let part = |p: &Value, s: &mut MediaShape| {
        s.wire_items |=
            is_uncanonical_part(p) || is_refusal_with_unread_text(p) || has_unread_text(p);
        s.system_images |= str_at(p, "type") == Some("input_image");
        scan_responses_part(p, s, true);
    };
    for el in instruction_elements(instructions) {
        match instruction_element(el) {
            Instruction::Part(p) => part(p, s),
            Instruction::TextMessage(m) | Instruction::Message(m) => {
                // The system text reads a message item's `content` only:
                // a non-blank `text` of its own would be lost, and so would
                // a `content` that is not a string, an array or null.
                s.wire_items |= has_words(m.get("text")) || is_unreadable_content(m.get("content"));
                for p in arr(m.get("content")) {
                    part(p, s);
                }
            }
            Instruction::Other(_) => s.wire_items = true,
        }
    }
}

/// Whether Responses input item `item` is a `reasoning` item with an `id`
/// and no `encrypted_content` (null counts as none): what the router
/// itself emits for reasoning from a non-OpenAI producer, and what a
/// stored OpenAI response's reasoning replays as. It stays family-bound
/// like any reasoning (a translation restores its signature by its text,
/// else drops it as unsigned). A reasoning item with `encrypted_content`
/// (the `store: false` shape Codex CLI sends) carries its own state and is
/// not one, and neither is one that holds its text in plain
/// ([`is_plain_reasoning`]): nothing needs to be stored for it. The one test
/// [`scan_media`] marks [`MediaShape::reasoning_ids`] by, whose target rule
/// is [`crate::media::reasoning_ids_ok`].
pub(crate) fn is_reasoning_by_id(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && present(item, "id")
        && !present(item, "encrypted_content")
        && !is_plain_reasoning(item)
}

/// Whether Responses input item `item` is a `reasoning` item with a
/// non-empty `content` array and no `encrypted_content` (null counts as
/// none): another model's reasoning in plain text. OpenAI refuses it in an
/// `input`, so a Codex account is sent the request without it
/// ([`crate::oauth::normalize_oauth_body`]).
pub(crate) fn is_plain_reasoning(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && !present(item, "encrypted_content")
        && arr(item.get("content")).next().is_some()
}

/// Whether `item` has key `k` with a non-null value.
fn present(item: &Value, k: &str) -> bool {
    item.get(k).is_some_and(|v| !v.is_null())
}

/// Whether parsed request `req` refers to Responses conversation state
/// ([`STATE_REF_FIELDS`]), which no wire but Responses has a form for: a
/// build for another wire ([`build_request`]) or an ACP harness refuses it
/// with [`STATE_REFS_RESPONSES_ONLY`] rather than drop it (the upstream
/// would answer without the earlier turns).
pub fn has_state_refs(req: &CanonicalRequest) -> bool {
    req.origin == Some(ApiDialect::OpenaiResponses) && has_state_ref(|k| req.extra.get(k))
}

/// The refusal of conversation state off the Responses wire ([`has_state_refs`]).
pub const STATE_REFS_RESPONSES_ONLY: &str = "conversation state (`previous_response_id`, \
     `conversation`) can only be sent on the OpenAI Responses wire";

/// Why parsed request `req` can only be sent on the Responses wire, if it
/// can: its stored prompt ([`has_stored_prompt`]), else its conversation
/// state ([`has_state_refs`]). Every build off that wire, and every ACP
/// harness, refuses with this ([`BuildError::Invalid`]).
pub fn responses_only_refusal(req: &CanonicalRequest) -> Option<&'static str> {
    if has_stored_prompt(req) {
        Some(STORED_PROMPT_RESPONSES_ONLY)
    } else if has_state_refs(req) {
        Some(STATE_REFS_RESPONSES_ONLY)
    } else {
        None
    }
}

/// A stored prompt's `variables`: values may be `input_image` /
/// `input_file` / `input_audio` parts, or arrays of them (one level), that
/// only the upstream's template places. They are counted (kinds, inline
/// bytes, file ids) as nested parts, and have no canonical form, so any
/// one makes the shape opaque (passthrough only). A `prompt` or
/// `variables` that is not an object is opaque too: its contents are
/// unknown.
fn scan_prompt_variables(prompt: &Value, s: &mut MediaShape) {
    let vars = match prompt.as_object().map(|p| p.get("variables")) {
        Some(None | Some(Value::Null)) => return,
        Some(Some(Value::Object(vars))) => vars,
        _ => {
            s.opaque = true;
            return;
        }
    };
    let parts = vars.values().flat_map(|v| match v {
        Value::Array(a) => a.iter(),
        v => std::slice::from_ref(v).iter(),
    });
    for part in parts {
        if matches!(
            str_at(part, "type"),
            Some("input_image" | "input_file" | "input_audio")
        ) {
            s.opaque = true;
            scan_responses_part(part, s, true);
        }
    }
}

fn scan_responses_part(part: &Value, s: &mut MediaShape, nested: bool) {
    use pill_router_core::Modality;
    match str_at(part, "type") {
        Some("input_image") => {
            let url = url_of(part.get("image_url"));
            if !has_words_str(url) && str_at(part, "file_id").is_some() {
                // An image by file id has no canonical form, beside a blank
                // URL too: a passthrough target reads the file id.
                s.file_ids.insert(FileProvider::Openai);
            }
            // Nor has one with no non-blank URL: the parser would send an
            // empty URL (and loses a file id beside a blank one).
            s.opaque |= !has_words_str(url);
            let image = url.map(|u| Payload::url(u, Modality::Image));
            s.add(Modality::Image, image, nested)
        }
        Some("input_audio") => {
            let url = str_at(part, "audio_url");
            if media_wire::audio_data_url(part).is_none() && has_words_str(str_at(part, "file_id"))
            {
                // Audio by file id, beside an `audio_url` no upstream can
                // read (blank, remote, not base64, not audio) too: a
                // passthrough target reads the file id. A blank id names no
                // file, so it pins nothing.
                s.file_ids.insert(FileProvider::Openai);
            }
            s.opaque |= media_wire::responses_audio(part).is_none();
            // Both forms travel in the body as sent, so both count.
            let audio = url.map(|u| Payload::url(u, Modality::Audio));
            s.add(Modality::Audio, audio, nested);
            let data = part.get("input_audio").and_then(|a| str_at(a, "data"));
            let audio = data.map(|d| Payload::data(d, Modality::Audio));
            s.add(Modality::Audio, audio, nested)
        }
        Some("input_file") => {
            let data = str_at(part, "file_data");
            let url = str_at(part, "file_url");
            let id = str_at(part, "file_id");
            if !has_words_str(data) && !has_words_str(url) && id.is_some() {
                s.file_ids.insert(FileProvider::Openai);
            }
            // The parser reads the first present of `file_data`, `file_url`
            // and `file_id`: when that source is blank or missing, the file
            // has no canonical form (the parser would send an empty URL,
            // even beside a usable later source).
            s.opaque |= !has_words_str(data.or(url).or(id));
            let name = str_at(part, "filename");
            let kind = file_container_kind(data, &[name, url]);
            let file = data.map(|d| Payload::data(d, Modality::File).named(name));
            s.add(kind, file, nested);
            s.price(url.map(|u| Payload::url(u, Modality::File).named(name)));
        }
        _ => {}
    }
}

/// Every remote image URL in Responses `body` that [`scan_media`] sees, to
/// be replaced where it is: a bare `input_image` item, the parts of any
/// item's `content` or `output`, a computer tool's screenshot, `instructions`
/// and a stored prompt's `variables`. A URL is remote unless it is blank or
/// has the `data:` scheme; an image by file id has none.
pub(crate) fn responses_image_urls(body: &mut Value) -> Vec<&mut String> {
    let mut urls = Vec::new();
    for (key, v) in body.as_object_mut().into_iter().flatten() {
        match key.as_str() {
            "input" => list_mut(v).for_each(|item| item_image_urls(item, &mut urls)),
            "instructions" => match v {
                Value::Array(els) => els
                    .iter_mut()
                    .for_each(|el| instruction_image_urls(el, &mut urls)),
                el => instruction_image_urls(el, &mut urls),
            },
            "prompt" => {
                let vars = v.get_mut("variables").and_then(Value::as_object_mut);
                for var in vars.into_iter().flat_map(|vars| vars.values_mut()) {
                    match var {
                        Value::Array(parts) => urls.extend(parts.iter_mut().filter_map(image_url)),
                        part => urls.extend(image_url(part)),
                    }
                }
            }
            _ => {}
        }
    }
    urls
}

fn list_mut(v: &mut Value) -> impl Iterator<Item = &mut Value> {
    v.as_array_mut().into_iter().flatten()
}

/// The remote image URLs of a Responses input item, as
/// [`scan_responses_item`] looks for them.
fn item_image_urls<'b>(item: &'b mut Value, urls: &mut Vec<&'b mut String>) {
    if is_state_item(item) {
        return;
    }
    let bare = str_at(item, "type") == Some("input_image");
    for (key, v) in item.as_object_mut().into_iter().flatten() {
        match key.as_str() {
            "image_url" if bare => urls.extend(remote_url(v)),
            "content" => urls.extend(list_mut(v).filter_map(image_url)),
            "output" if str_at(v, "type") == Some("computer_screenshot") => {
                urls.extend(v.get_mut("image_url").and_then(remote_url));
            }
            "output" => urls.extend(list_mut(v).filter_map(image_url)),
            _ => {}
        }
    }
}

/// The remote image URLs of an element of `instructions`, as
/// [`scan_instructions`] looks for them.
fn instruction_image_urls<'b>(el: &'b mut Value, urls: &mut Vec<&'b mut String>) {
    match instruction_element(el) {
        Instruction::Part(_) => urls.extend(image_url(el)),
        Instruction::TextMessage(_) | Instruction::Message(_) => {
            let content = el.get_mut("content").into_iter();
            urls.extend(content.flat_map(list_mut).filter_map(image_url));
        }
        Instruction::Other(_) => {}
    }
}

/// The remote URL of an `input_image` part.
fn image_url(part: &mut Value) -> Option<&mut String> {
    if str_at(part, "type") != Some("input_image") {
        return None;
    }
    part.get_mut("image_url").and_then(remote_url)
}

/// The remote URL in an `image_url`: a string, or `{"url": ...}` ([`url_of`]).
fn remote_url(v: &mut Value) -> Option<&mut String> {
    let url = match v {
        Value::String(url) => url,
        v => match v.get_mut("url") {
            Some(Value::String(url)) => url,
            _ => return None,
        },
    };
    let remote = !url.trim().is_empty() && !crate::canonical::is_data_url(url);
    remote.then_some(url)
}

fn scan_gemini_part(part: &Value, s: &mut MediaShape) {
    let mime = mime_of;
    if let Some(d) = part.get("inlineData").or_else(|| part.get("inline_data")) {
        s.add(
            pill_router_core::Modality::from_mime(mime(d).unwrap_or_default()),
            str_at(d, "data")
                .map(|data| Payload::data(data, pill_router_core::Modality::File).typed(mime(d))),
            false,
        );
    }
    if let Some(f) = part.get("fileData").or_else(|| part.get("file_data")) {
        let kind = file_kind(
            mime(f),
            None,
            &[str_at(f, "fileUri").or_else(|| str_at(f, "file_uri"))],
        );
        s.add(kind, None, false);
    }
}

/// Client-dialect error body with a machine-readable `code` (for Anthropic
/// clients too, beside the usual `type`).
pub fn error_body_with_code(client: ApiDialect, kind: &str, code: &str, message: &str) -> Value {
    match client {
        ApiDialect::AnthropicMessages => {
            json!({"type": "error", "error": {"type": kind, "code": code, "message": message}})
        }
        _ => json!({"error": {"message": message, "type": kind, "code": code}}),
    }
}

/// One assembled output part.
#[derive(Debug, Clone, PartialEq)]
pub enum OutPart {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    Image {
        media_type: String,
        data: String,
    },
    /// Refusal text (coalesced from adjacent refusal deltas).
    Refusal(String),
    /// An opaque Responses output item, kept verbatim.
    Raw(Value),
}

/// Reduction of a full event sequence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Assembled {
    pub id: Option<String>,
    pub model: Option<String>,
    pub parts: Vec<OutPart>,
    pub usage: Usage,
    pub stop: Option<String>,
    pub error: Option<(crate::canonical::ErrorKind, String)>,
}

impl Assembled {
    pub fn from_events(events: &[StreamEvent]) -> Self {
        let mut a = Assembled::default();
        for ev in events {
            a.push(ev);
        }
        a
    }

    pub fn push(&mut self, ev: &StreamEvent) {
        match ev {
            StreamEvent::MessageStart { id, model } => {
                if self.id.is_none() {
                    self.id = id.clone();
                }
                if self.model.is_none() {
                    self.model = model.clone();
                }
            }
            StreamEvent::TextDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Text(t)) => t.push_str(text),
                _ => self.parts.push(OutPart::Text(text.clone())),
            },
            StreamEvent::ThinkingDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Thinking {
                    text: t,
                    signature: None,
                }) => t.push_str(text),
                _ => self.parts.push(OutPart::Thinking {
                    text: text.clone(),
                    signature: None,
                }),
            },
            StreamEvent::SignatureDelta { signature } => {
                let slot = self.parts.iter_mut().rev().find_map(|p| match p {
                    OutPart::Thinking {
                        signature: s @ None,
                        ..
                    } => Some(s),
                    _ => None,
                });
                match slot {
                    Some(s) => *s = Some(signature.clone()),
                    None => self.parts.push(OutPart::Thinking {
                        text: String::new(),
                        signature: Some(signature.clone()),
                    }),
                }
            }
            StreamEvent::ToolCallStart { id, name } => self.parts.push(OutPart::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: String::new(),
            }),
            StreamEvent::ToolCallDelta { id, arguments } => {
                if let Some(OutPart::ToolCall { arguments: a, .. }) = self
                    .parts
                    .iter_mut()
                    .rev()
                    .find(|p| matches!(p, OutPart::ToolCall { id: i, .. } if i == id))
                {
                    a.push_str(arguments);
                }
            }
            StreamEvent::ImageOutput { media_type, data } => self.parts.push(OutPart::Image {
                media_type: media_type.clone(),
                data: data.clone(),
            }),
            StreamEvent::RefusalDelta { text } => match self.parts.last_mut() {
                Some(OutPart::Refusal(r)) => r.push_str(text),
                _ => self.parts.push(OutPart::Refusal(text.clone())),
            },
            StreamEvent::RawItem { item } => self.parts.push(OutPart::Raw(item.clone())),
            StreamEvent::Usage { usage } => self.usage.merge(usage),
            StreamEvent::Stop { reason } => self.stop = Some(reason.clone()),
            StreamEvent::Error { kind, message } => self.error = Some((*kind, message.clone())),
            StreamEvent::Progress | StreamEvent::Keepalive => {}
        }
    }

    pub fn has_tool_calls(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, OutPart::ToolCall { .. }))
    }

    pub fn has_output(&self) -> bool {
        self.parts.iter().any(|p| match p {
            OutPart::Text(t) => !t.is_empty(),
            OutPart::Thinking { text, .. } => !text.is_empty(),
            OutPart::Refusal(r) => !r.is_empty(),
            _ => true,
        })
    }
}

/// Canonical stop reasons: `end_turn`, `tool_use`, `max_tokens`, `stop_sequence`, `refusal`.
pub fn norm_stop(reason: &str) -> String {
    match reason {
        "stop" | "STOP" | "end_turn" | "completed" => "end_turn",
        "length" | "max_tokens" | "MAX_TOKENS" | "max_output_tokens" => "max_tokens",
        "tool_calls" | "function_call" | "tool_use" => "tool_use",
        "stop_sequence" => "stop_sequence",
        // Gemini blocks a candidate for policy under several reasons.
        "content_filter"
        | "SAFETY"
        | "refusal"
        | "PROHIBITED_CONTENT"
        | "BLOCKLIST"
        | "SPII"
        | "RECITATION"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => "refusal",
        other => other,
    }
    .to_string()
}

pub(crate) fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

pub(crate) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The text of a `refusal` content part (Responses, or a Chat assistant
/// message's): its `refusal` as sent, or `None` when that is missing,
/// empty, whitespace only or not a string (it carries nothing). The parse
/// gives it a canonical form, text in its message's turn with no marker
/// added (the router never puts its own words in model context):
/// assistant text in an assistant message, as the Anthropic writer renders
/// a refusal (a same-origin rebuild sends it as `output_text`), and system
/// text in a `system` / `developer` message.
pub(crate) fn refusal_text(part: &Value) -> Option<String> {
    part.get("refusal")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

/// Whether `v` holds words: present, not null and not a blank string (a
/// number, an object or an array counts, as default-deny).
fn has_words(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
}

/// Whether string `v` is present and not blank.
fn has_words_str(v: Option<&str>) -> bool {
    v.is_some_and(|s| !s.trim().is_empty())
}

/// Whether content part `part` is a text part whose words the parse does
/// not read: its `type` is missing, null, `text`, `input_text` or
/// `output_text`, and its `text` is present, not null and not a string (a
/// number, an object, an array, a bool). Every parser reads a text part's
/// `text` as a string only ([`flatten_text`] and [`untyped_text`] too), so
/// it marks [`MediaShape::wire_items`] wherever a part is read by its
/// `text`, on every wire, rather than lose those words: passthrough only.
/// [`is_text_part`] refuses such a part too.
pub(crate) fn has_unread_text(part: &Value) -> bool {
    let text_typed = match part.get("type") {
        None | Some(Value::Null) => true,
        Some(t) => matches!(t.as_str(), Some("text" | "input_text" | "output_text")),
    };
    text_typed
        && part
            .get("text")
            .is_some_and(|t| !(t.is_null() || t.is_string()))
}

/// Whether content part `part` is a `refusal` part whose words the parse
/// does not read: it has a non-blank `text` ([`has_words`]), whatever its
/// `refusal`. Every parser reads a `refusal` part by its `refusal` only
/// ([`refusal_text`]: the system text, [`is_text_part`] and the message
/// parse alike), so it marks [`MediaShape::wire_items`] wherever a
/// `refusal` part is translated (a Responses message of any role or a
/// non-string `instructions`, a chat `user` or `assistant` message) rather
/// than lose those words: passthrough only.
pub(crate) fn is_refusal_with_unread_text(part: &Value) -> bool {
    str_at(part, "type") == Some("refusal") && has_words(part.get("text"))
}

/// Text content of a tool result value (string or array of text blocks):
/// each element's `text` string, or the element itself when it is a
/// string, joined by newlines. Every other element is left out, so each
/// content array a parser flattens with this is guarded: its images are
/// lifted (tool results) or mark [`MediaShape::system_images`] (system
/// content), its other known media are nested ([`MediaShape::nested`]),
/// and any part off the dialect's allow-list, or a text part with a
/// non-string `text` ([`has_unread_text`]), marks
/// [`MediaShape::wire_items`] ([`is_uncanonical_output_part`],
/// [`is_uncanonical_chat_part`], [`is_uncanonical_anthropic_part`]), so
/// nothing it leaves out reaches a translation silently. The one exception
/// is an Anthropic `tool_reference` in a `tool_result`: left out unmarked,
/// as redundant, since every translation and rebuild carries the client's
/// full `tools`, none deferred ([`is_uncanonical_anthropic_part`]).
pub(crate) fn flatten_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| {
                i.get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| i.as_str().map(str::to_string))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Normalize a thinking config into `{effort?, budget_tokens?}`.
pub(crate) fn effort_to_budget(effort: &str) -> u64 {
    match effort {
        "minimal" => 512,
        "low" => 2048,
        "high" => 16_000,
        "xhigh" | "max" => 32_000,
        _ => 6_000,
    }
}

pub(crate) fn budget_to_effort(budget: u64) -> &'static str {
    match budget {
        0..=1024 => "minimal",
        1025..=4096 => "low",
        4097..=12_000 => "medium",
        _ => "high",
    }
}

/// Whether an effort turns thinking off (`"none"`, any case or padding).
pub(crate) fn effort_is_none(effort: &str) -> bool {
    effort.trim().eq_ignore_ascii_case("none")
}

/// Whether a neutral thinking config only asks for adaptive thinking, with
/// no effort or budget of its own.
fn adaptive_only(t: &Value) -> bool {
    t.get("adaptive").and_then(Value::as_bool) == Some(true)
        && t.get("effort").is_none()
        && t.get("budget_tokens").is_none()
}

/// OpenAI reasoning effort. `"none"` is passed on as is: OpenAI takes it as
/// "no reasoning", which dropping the field would not mean.
pub(crate) fn thinking_effort(t: &Value) -> Option<String> {
    if let Some(e) = t.get("effort").and_then(Value::as_str) {
        return Some(e.to_string());
    }
    if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64) {
        return Some(budget_to_effort(b).to_string());
    }
    adaptive_only(t).then(|| "medium".to_string())
}

/// Thinking token budget (Anthropic budget mode, Gemini). `effort: "none"`
/// means no thinking.
pub(crate) fn thinking_budget(t: &Value) -> Option<u64> {
    if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64) {
        return Some(b);
    }
    if let Some(e) = t.get("effort").and_then(Value::as_str) {
        return (!effort_is_none(e)).then(|| effort_to_budget(e));
    }
    adaptive_only(t).then_some(6_000)
}

/// The name an OpenAI function `tool_choice` object gives its tool, in the
/// order [`tool_choice_from_openai`] reads it: `function.name` (the chat
/// shape) first, else a top-level `name` (the Responses shape). Any JSON
/// value; the caller decides what a non-string one means.
pub(crate) fn openai_choice_name(choice: &Value) -> Option<&Value> {
    choice
        .get("function")
        .and_then(|f| f.get("name"))
        .or_else(|| choice.get("name"))
}

/// Canonical tool_choice is Anthropic-shaped: `{type: auto|any|tool|none, name?}`.
pub(crate) fn tool_choice_from_openai(v: &Value) -> Value {
    match v {
        Value::String(s) => match s.as_str() {
            "required" => json!({"type": "any"}),
            "none" => json!({"type": "none"}),
            _ => json!({"type": "auto"}),
        },
        Value::Object(_) => {
            let name = openai_choice_name(v).and_then(Value::as_str);
            match name {
                Some(n) => json!({"type": "tool", "name": n}),
                None => json!({"type": "auto"}),
            }
        }
        _ => json!({"type": "auto"}),
    }
}

pub(crate) fn tool_choice_to_openai(v: &Value, responses: bool) -> Value {
    match v.get("type").and_then(Value::as_str) {
        Some("any") => json!("required"),
        Some("none") => json!("none"),
        Some("tool") => {
            let name = v.get("name").and_then(Value::as_str).unwrap_or_default();
            if responses {
                json!({"type": "function", "name": name})
            } else {
                json!({"type": "function", "function": {"name": name}})
            }
        }
        _ => json!("auto"),
    }
}

/// Parse a JSON string of tool arguments; keep raw text if it is not JSON.
pub(crate) fn parse_args(s: &str) -> Value {
    if s.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`responses_image_urls`] finds an image wherever [`scan_media`] counts
    /// one, and nowhere else: a place one of them learns, the other must too.
    #[test]
    fn remote_images_are_looked_for_where_the_scan_counts_them() {
        let data = format!("data:image/png;base64,{}", "A".repeat(20_000));
        let part = |url: &Value| json!({"type": "input_image", "image_url": url, "detail": "low"});
        let list = |url: &Value| json!([{"type": "input_text", "text": "q"}, "s", part(url)]);
        // The body with an image at each place, and whether it is one.
        type At<'a> = &'a dyn Fn(&Value) -> Value;
        let item = |item: Value| json!({"input": [{"role": "user", "content": "q"}, item]});
        let places: [(bool, At); 24] = [
            (true, &|u| item(part(u))),
            (true, &|u| item(json!({"role": "user", "content": list(u)}))),
            (true, &|u| {
                item(json!({"role": "assistant", "content": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "message", "role": "system", "content": list(u)}))
            }),
            (true, &|u| {
                item(json!({"role": "developer", "content": list(u)}))
            }),
            (true, &|u| {
                item(json!({"role": "future", "content": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "future_item", "content": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "function_call_output", "output": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "custom_tool_call_output", "output": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "future_output", "output": list(u)}))
            }),
            (true, &|u| {
                item(json!({"type": "computer_call_output",
                    "output": {"type": "computer_screenshot", "image_url": u}}))
            }),
            (true, &|u| json!({"instructions": list(u)})),
            (true, &|u| json!({"instructions": part(u)})),
            (
                true,
                &|u| json!({"instructions": [{"role": "developer", "content": list(u)}]}),
            ),
            (
                true,
                &|u| json!({"instructions": [{"type": "message", "content": list(u)}]}),
            ),
            (
                true,
                &|u| json!({"prompt": {"id": "p", "variables": {"a": "x", "b": part(u)}}}),
            ),
            (
                true,
                &|u| json!({"prompt": {"id": "p", "variables": {"b": list(u)}}}),
            ),
            // No image is read here.
            (false, &|u| {
                item(json!({"type": "item_reference", "id": "i", "content": list(u)}))
            }),
            (false, &|u| {
                item(json!({"type": "future_item", "image_url": u}))
            }),
            (false, &|u| {
                item(json!({"type": "future_output", "output": part(u)}))
            }),
            (
                false,
                &|u| json!({"instructions": [{"type": "future_part", "content": list(u)}]}),
            ),
            (
                false,
                &|u| json!({"prompt": {"id": "p", "variables": {"b": [list(u)]}}}),
            ),
            (
                false,
                &|u| json!({"tools": [{"type": "image_generation", "input_image_mask": part(u)}]}),
            ),
            (false, &|u| json!({"metadata": part(u)})),
        ];
        for (is_image, at) in places {
            for wrap in [|u: &str| json!(u), |u: &str| json!({"url": u, "x": 1})] {
                let inline = at(&wrap(&data));
                let counted = scan_media(ApiDialect::OpenaiResponses, &inline).file_excess;
                assert_eq!(counted > 0, is_image, "{}", at(&wrap("u")));
                let mut remote = at(&wrap(" https://x/a.png"));
                let mut urls = responses_image_urls(&mut remote);
                assert_eq!(urls.len(), usize::from(is_image), "{}", at(&wrap("u")));
                for url in &mut urls {
                    **url = data.clone();
                }
                if is_image {
                    assert_eq!(remote, inline);
                }
                // Nothing to fetch.
                for url in [data.as_str(), " DATA:image/svg+xml,<svg/>", "", " \n"] {
                    let mut body = at(&wrap(url));
                    assert!(responses_image_urls(&mut body).is_empty(), "{body}");
                }
            }
        }
        for mut body in [
            json!(null),
            json!({"input": "q", "instructions": 1, "prompt": "p"}),
        ] {
            assert!(responses_image_urls(&mut body).is_empty());
        }
    }

    /// Claude's `schema_enforcement_failed` and `model_context_window_exceeded`
    /// stops pass `norm_stop` as is, and every client writer puts a value its
    /// wire documents on them: Anthropic keeps them, Chat Completions says
    /// `length`, Responses is `incomplete` for `max_output_tokens`, and a
    /// Gemini client (never a client wire here) gets the Chat Completions
    /// form. A non-streamed OpenAI-wire reply drops its tool calls on a
    /// schema miss only.
    #[test]
    fn unusable_output_stops_read_as_truncated_on_every_wire() {
        for reason in ["schema_enforcement_failed", "model_context_window_exceeded"] {
            check_unusable_stop(reason);
        }
    }

    /// When the upstream only sends keepalives for the keepalive interval, a
    /// translated Chat stream gets an SSE comment (never a data frame) and a
    /// Responses stream a `keepalive` event; with output flowing, none.
    #[test]
    fn translated_streams_send_keepalives_during_a_silent_think() {
        use std::time::Duration;
        let think = [
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: None,
            },
            StreamEvent::Progress,
            StreamEvent::Progress,
            StreamEvent::Progress,
            StreamEvent::SignatureDelta {
                signature: "s".into(),
            },
            StreamEvent::TextDelta { text: "ok".into() },
            StreamEvent::Stop {
                reason: "end_turn".into(),
            },
        ];
        let run = |mut w: Box<dyn Writer>| -> Vec<Bytes> {
            let mut out: Vec<Bytes> = think.iter().flat_map(|e| w.write(e)).collect();
            out.extend(w.finish());
            out
        };
        let check = |bytes: &[Bytes], comments: usize, events: usize| {
            let text: String = bytes.iter().map(|b| String::from_utf8_lossy(b)).collect();
            let count = |what: &str| text.split("\n\n").filter(|f| f.starts_with(what)).count();
            assert_eq!(count(": keepalive"), comments, "{text}");
            assert_eq!(count("event: keepalive\n"), events, "{text}");
            // Every data line is whole JSON (or `[DONE]`); no comment inside one.
            for line in text.lines().filter_map(|l| l.strip_prefix("data: ")) {
                assert!(
                    line == "[DONE]" || serde_json::from_str::<Value>(line).is_ok(),
                    "{line}"
                );
            }
            assert!(text.contains("ok"), "{text}");
        };
        let zero = Duration::ZERO;
        check(
            &run(Box::new(
                openai_chat::ChatWriter::new("m").with_keepalive_every(zero),
            )),
            3,
            0,
        );
        check(
            &run(Box::new(
                openai_responses::ResponsesWriter::new("m").with_keepalive_every(zero),
            )),
            0,
            3,
        );
        // The default interval: a quick think sends none.
        check(&run(writer_for(ApiDialect::OpenaiChat, "m")), 0, 0);
        check(&run(writer_for(ApiDialect::OpenaiResponses, "m")), 0, 0);
    }

    /// The keepalives of a Responses stream: a comment before
    /// `response.created`, then events that hold a type and the next
    /// `sequence_number` and nothing else, for an empty thinking delta too.
    #[test]
    fn responses_keepalives_are_numbered_events_once_the_stream_has_started() {
        let mut w = openai_responses::ResponsesWriter::new("m")
            .with_keepalive_every(std::time::Duration::ZERO);
        assert_eq!(w.write(&StreamEvent::Keepalive), [KEEPALIVE_COMMENT]);
        let start = StreamEvent::MessageStart {
            id: None,
            model: None,
        };
        let empty = StreamEvent::ThinkingDelta { text: "".into() };
        let mut out = w.write(&start);
        // The first empty delta opens the item, which is an event already.
        for ev in [&empty, &empty, &StreamEvent::Keepalive, &empty] {
            out.extend(w.write(ev));
        }
        out.extend(w.write(&StreamEvent::TextDelta { text: "ok".into() }));
        out.extend(w.finish());
        let frames: Vec<Value> = out
            .iter()
            .map(|b| {
                let text = std::str::from_utf8(b).unwrap();
                let data = text.lines().find_map(|l| l.strip_prefix("data: "));
                serde_json::from_str(data.unwrap()).unwrap()
            })
            .collect();
        for (n, f) in frames.iter().enumerate() {
            assert_eq!(f["sequence_number"], n, "{f}");
        }
        let types: Vec<&str> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(
            types[..7],
            [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "keepalive",
                "keepalive",
                "keepalive",
                "response.output_item.done",
            ]
        );
        assert_eq!(
            frames[3],
            json!({"type": "keepalive", "sequence_number": 3})
        );
        assert!(!types[7..].contains(&"keepalive"), "{types:?}");
        assert_eq!(frames[6]["item"]["summary"], json!([]));
    }

    /// A `Keepalive` is written exactly as `Progress` on every client wire:
    /// at each point of a stream, both give the same bytes from the same
    /// writer, but for the number of a Responses event (a keepalive comment on
    /// Chat and event on Responses when quiet, nothing on Anthropic, and a
    /// signed thinking block left open).
    #[test]
    fn keepalives_are_written_exactly_as_progress() {
        use std::time::Duration;
        let stream = [
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: None,
            },
            StreamEvent::Progress,
            StreamEvent::ThinkingDelta { text: "".into() },
            StreamEvent::Progress,
            StreamEvent::SignatureDelta {
                signature: "s1".into(),
            },
            StreamEvent::Progress,
            StreamEvent::SignatureDelta {
                signature: "s2".into(),
            },
            StreamEvent::Progress,
            StreamEvent::TextDelta { text: "ok".into() },
            StreamEvent::Progress,
            StreamEvent::Stop {
                reason: "end_turn".into(),
            },
        ];
        let unnumbered = |out: &[Bytes]| -> Vec<String> {
            out.iter()
                .map(|b| {
                    let text = String::from_utf8_lossy(b);
                    match text.split_once("data: ") {
                        Some((head, data)) => {
                            let mut v: Value = serde_json::from_str(data).unwrap();
                            v.as_object_mut().unwrap().remove("sequence_number");
                            format!("{head}{v}")
                        }
                        None => text.into_owned(),
                    }
                })
                .collect()
        };
        let check = |name: &str, mut w: Box<dyn Writer>| {
            let mut all = Vec::new();
            for ev in &stream {
                if matches!(ev, StreamEvent::Progress) {
                    let k = w.write(&StreamEvent::Keepalive);
                    let p = w.write(&StreamEvent::Progress);
                    assert_eq!(unnumbered(&k), unnumbered(&p), "{name}");
                    all.extend(k);
                    all.extend(p);
                } else {
                    all.extend(w.write(ev));
                }
            }
            all.extend(w.finish());
            let text: String = all.iter().map(|b| String::from_utf8_lossy(b)).collect();
            assert!(text.contains("ok"), "{name}: {text}");
            text
        };
        let zero = Duration::ZERO;
        for (name, w) in [
            (
                "chat",
                Box::new(openai_chat::ChatWriter::new("m").with_keepalive_every(zero))
                    as Box<dyn Writer>,
            ),
            (
                "responses",
                Box::new(openai_responses::ResponsesWriter::new("m").with_keepalive_every(zero)),
            ),
            ("chat-default", writer_for(ApiDialect::OpenaiChat, "m")),
            (
                "responses-default",
                writer_for(ApiDialect::OpenaiResponses, "m"),
            ),
        ] {
            check(name, w);
        }
        // Anthropic: nothing written for either, and the signed thinking
        // block stays one block (a keepalive never closes it).
        let text = check(
            "anthropic",
            writer_for_producer(
                ApiDialect::AnthropicMessages,
                "m",
                pill_router_core::ModelFamily::Claude,
            ),
        );
        assert_eq!(text.matches("\"signature_delta\"").count(), 2, "{text}");
        assert_eq!(
            text.matches("event: content_block_stop").count(),
            2,
            "{text}"
        );
    }

    fn check_unusable_stop(r: &str) {
        assert_eq!(norm_stop(r), r);
        let drops_calls = r == "schema_enforcement_failed";
        let events = |tool: bool| {
            let mut evs = vec![
                StreamEvent::MessageStart {
                    id: Some("m1".into()),
                    model: None,
                },
                StreamEvent::TextDelta {
                    text: "{\"a\":".into(),
                },
            ];
            if tool {
                evs.push(StreamEvent::ToolCallStart {
                    id: "t1".into(),
                    name: "f".into(),
                });
                evs.push(StreamEvent::ToolCallDelta {
                    id: "t1".into(),
                    arguments: "{".into(),
                });
            }
            evs.push(StreamEvent::Stop { reason: r.into() });
            evs
        };
        let stream = |client: ApiDialect, evs: &[StreamEvent]| -> Vec<Value> {
            let mut w = writer_for(client, "m");
            let mut bytes: Vec<Bytes> = evs.iter().flat_map(|e| w.write(e)).collect();
            bytes.extend(w.finish());
            bytes
                .iter()
                .flat_map(|b| {
                    String::from_utf8_lossy(b)
                        .lines()
                        .filter_map(|l| l.strip_prefix("data: "))
                        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        for tool in [false, true] {
            let evs = events(tool);
            // Anthropic: its own documented value, tool calls as sent.
            let a = assemble(ApiDialect::AnthropicMessages, "m", &evs);
            assert_eq!(a["stop_reason"], r, "{a}");
            let tool_uses = a["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .count();
            assert_eq!(tool_uses, usize::from(tool), "{a}");
            let frames = stream(ApiDialect::AnthropicMessages, &evs);
            assert!(
                frames
                    .iter()
                    .any(|f| f["type"] == "message_delta" && f["delta"]["stop_reason"] == r),
                "{frames:?}"
            );
            // Chat Completions (and Gemini, which falls back to it): `length`,
            // and no tool calls in a non-streamed reply.
            for client in [ApiDialect::OpenaiChat, ApiDialect::GeminiNative] {
                let c = assemble(client, "m", &evs);
                assert_eq!(c["choices"][0]["finish_reason"], "length", "{c}");
                let calls = c["choices"][0]["message"]
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                assert_eq!(calls, usize::from(tool && !drops_calls), "{c}");
                let frames = stream(client, &evs);
                let reasons: Vec<&Value> = frames
                    .iter()
                    .filter_map(|f| f.pointer("/choices/0/finish_reason"))
                    .filter(|r| !r.is_null())
                    .collect();
                assert_eq!(reasons, vec![&json!("length")], "{frames:?}");
            }
            // Responses: incomplete for `max_output_tokens`, no function calls.
            let resp = assemble(ApiDialect::OpenaiResponses, "m", &evs);
            assert_eq!(resp["status"], "incomplete", "{resp}");
            assert_eq!(
                resp["incomplete_details"],
                json!({"reason": "max_output_tokens"})
            );
            let calls = resp["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["type"] == "function_call")
                .count();
            assert_eq!(calls, usize::from(tool && !drops_calls), "{resp}");
            let frames = stream(ApiDialect::OpenaiResponses, &evs);
            let last = frames.last().expect("frames");
            assert_eq!(last["type"], "response.incomplete", "{last}");
            assert_eq!(
                last["response"]["incomplete_details"]["reason"],
                "max_output_tokens"
            );
        }
        // Other stops keep their tool calls.
        let mut evs = events(true);
        evs.pop();
        evs.push(StreamEvent::Stop {
            reason: "tool_use".into(),
        });
        let c = assemble(ApiDialect::OpenaiChat, "m", &evs);
        assert_eq!(c["choices"][0]["finish_reason"], "tool_calls", "{c}");
        assert!(output_unusable(r) && !output_unusable("max_tokens"));
    }

    /// A same-origin Responses rebuild (a provider whose rewrite rebuilds
    /// the body) sends the client's `store` as passthrough would: its value
    /// as sent, or no key when it sent none. A request from another wire
    /// is never stored, whatever its own `store` says.
    #[test]
    fn a_responses_rebuild_keeps_the_clients_store() {
        let r = ApiDialect::OpenaiResponses;
        for store in [Some(true), Some(false), None] {
            let mut body = json!({"model": "m", "input": "q", "previous_response_id": "resp_x"});
            if let Some(s) = store {
                body["store"] = json!(s);
            }
            let req = parse_request(r, &body).unwrap();
            let v = build_request(r, &req, "up").unwrap();
            assert_eq!(v.get("store").and_then(Value::as_bool), store, "{body}");
            assert_eq!(v["previous_response_id"], "resp_x", "{body}");
            assert_eq!(v["model"], "up", "{body}");
        }
        // Another client wire (chat has a `store` of its own): `false`.
        for store in [Some(true), None] {
            let mut body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}]});
            if let Some(s) = store {
                body["store"] = json!(s);
            }
            let req = parse_request(ApiDialect::OpenaiChat, &body).unwrap();
            let v = build_request(r, &req, "up").unwrap();
            assert_eq!(v["store"], json!(false), "{body}");
        }
        let body =
            json!({"model": "m", "max_tokens": 9, "messages": [{"role": "user", "content": "q"}]});
        let req = parse_request(ApiDialect::AnthropicMessages, &body).unwrap();
        let v = build_request(r, &req, "up").unwrap();
        assert_eq!(v["store"], json!(false), "{body}");
        // A request with no origin (built in the router) is never stored.
        let v = build_request(r, &CanonicalRequest::default(), "up").unwrap();
        assert_eq!(v["store"], json!(false));
    }

    /// A same-origin Responses rebuild sends the client's `reasoning` as
    /// sent, whole (M3): its `summary` and any other key, never the
    /// builder's `summary: "auto"`.
    #[test]
    fn a_responses_rebuild_sends_the_clients_reasoning_whole() {
        let r = ApiDialect::OpenaiResponses;
        let body = json!({"model": "m", "input": "q",
            "include": ["file_search_call.results"],
            "reasoning": {"effort": "high", "summary": "detailed"}});
        let req = parse_request(r, &body).unwrap();
        // The effort still reaches the canonical request.
        assert_eq!(req.thinking, Some(json!({"effort": "high"})));
        let v = build_request(r, &req, "up").unwrap();
        assert_eq!(
            v["reasoning"],
            json!({"effort": "high", "summary": "detailed"})
        );
        // The client's entries first, then the builder's.
        assert_eq!(
            v["include"],
            json!(["file_search_call.results", "reasoning.encrypted_content"])
        );
        // No `summary` sent when the client set none.
        let body = json!({"model": "m", "input": "q", "reasoning": {"effort": "low"}});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert_eq!(v["reasoning"], json!({"effort": "low"}), "{v}");
        assert_eq!(v["include"], json!(["reasoning.encrypted_content"]), "{v}");
        // Keys the builder never knew travel too, and so does a
        // `reasoning` with no effort (no builder output at all).
        let body = json!({"model": "m", "input": "q",
            "reasoning": {"effort": "medium", "generate_summary": "concise"}});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert_eq!(
            v["reasoning"],
            json!({"effort": "medium", "generate_summary": "concise"})
        );
        let body = json!({"model": "m", "input": "q", "reasoning": {"summary": "auto"}});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert_eq!(v["reasoning"], json!({"summary": "auto"}), "{v}");
        assert!(v.get("include").is_none(), "{v}");
        // No client `reasoning`: the builder's output, as before.
        let body = json!({"model": "m", "input": "q"});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert!(v.get("reasoning").is_none(), "{v}");
        assert!(v.get("include").is_none(), "{v}");
    }

    /// A same-origin Responses `include`: the client's array first, the
    /// builder's entries it lacks after (no duplicate); a value that is not
    /// an array is sent verbatim, as passthrough would.
    #[test]
    fn a_responses_rebuild_unions_the_clients_include() {
        let r = ApiDialect::OpenaiResponses;
        for (include, want) in [
            (
                json!([
                    "reasoning.encrypted_content",
                    "message.output_text.logprobs"
                ]),
                json!([
                    "reasoning.encrypted_content",
                    "message.output_text.logprobs"
                ]),
            ),
            (json!([]), json!(["reasoning.encrypted_content"])),
            (
                json!("file_search_call.results"),
                json!("file_search_call.results"),
            ),
            (json!({"x": 1}), json!({"x": 1})),
            (json!(null), json!(null)),
        ] {
            let body = json!({"model": "m", "input": "q", "include": include,
                "reasoning": {"effort": "high"}});
            let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
            assert_eq!(v["include"], want, "{body}");
        }
        // With no builder entry (no effort), the client's array as sent.
        let body = json!({"model": "m", "input": "q", "include": ["a", "b"]});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert_eq!(v["include"], json!(["a", "b"]));
    }

    /// A same-origin Responses rebuild sends the client's `tools` and
    /// `tool_choice` byte for byte: a function tool's `strict`, a `custom`
    /// tool and a hosted one, and an `allowed_tools` choice (the builder
    /// knew function tools only and widened that choice to `auto`). A key
    /// the client did not send stays absent. The canonical parse is
    /// unchanged (its function tools only).
    #[test]
    fn a_responses_rebuild_sends_the_clients_tools_verbatim() {
        let r = ApiDialect::OpenaiResponses;
        let tools = json!([
            {"type": "function", "name": "f", "description": "d", "strict": true,
             "parameters": {"type": "object", "properties": {}, "additionalProperties": false}},
            {"type": "custom", "name": "apply_patch", "description": "Apply a patch.",
             "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}},
            {"type": "web_search"}
        ]);
        let choice = json!({"type": "allowed_tools", "mode": "required",
            "tools": [{"type": "function", "name": "f"}, {"type": "custom", "name": "apply_patch"}]});
        let body = json!({"model": "m", "input": "q", "tools": tools, "tool_choice": choice});
        let req = parse_request(r, &body).unwrap();
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "f");
        let v = build_request(r, &req, "up").unwrap();
        assert_eq!(v["tools"], tools, "{v}");
        assert_eq!(v["tool_choice"], choice, "{v}");
        // A custom choice is not re-mapped to a function one.
        let choice = json!({"type": "custom", "name": "apply_patch"});
        let body = json!({"model": "m", "input": "q", "tools": tools, "tool_choice": choice});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert_eq!(v["tool_choice"], choice, "{v}");
        // Neither key sent: neither built.
        let body = json!({"model": "m", "input": "q"});
        let v = build_request(r, &parse_request(r, &body).unwrap(), "up").unwrap();
        assert!(
            v.get("tools").is_none() && v.get("tool_choice").is_none(),
            "{v}"
        );
        // The same request built for another wire gets the canonical
        // function tool only (the router never plans one: the mark).
        let body = json!({"model": "m", "input": "q", "tools": tools});
        let req = parse_request(r, &body).unwrap();
        let v = build_request(ApiDialect::OpenaiChat, &req, "up").unwrap();
        assert_eq!(v["tools"].as_array().map(Vec::len), Some(1), "{v}");
        assert_eq!(v["tools"][0]["function"]["name"], "f", "{v}");
    }

    /// Coverage: a chat client's tools built for the Responses wire are the
    /// builder's canonical function tools and mapped choice, as before
    /// (nothing of the client's `extra` crosses wires).
    #[test]
    fn a_chat_to_responses_tools_build_is_unchanged() {
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}],
            "tools": [{"type": "function", "function": {"name": "f", "description": "d",
                "strict": true, "parameters": {"type": "object"}}}],
            "tool_choice": {"type": "function", "function": {"name": "f"}}});
        let req = parse_request(ApiDialect::OpenaiChat, &body).unwrap();
        let v = build_request(ApiDialect::OpenaiResponses, &req, "up").unwrap();
        assert_eq!(
            v["tools"],
            json!([{"type": "function", "name": "f", "description": "d",
                "parameters": {"type": "object"}}])
        );
        assert_eq!(v["tool_choice"], json!({"type": "function", "name": "f"}));
    }

    /// A build for the Responses wire from another client wire is what it
    /// was before the same-origin precedence (M3): the builder's
    /// `reasoning` and `include`, nothing of the client's `extra`.
    #[test]
    fn a_chat_to_responses_build_is_unchanged() {
        let body = json!({"model": "m", "reasoning_effort": "high",
            "include": ["file_search_call.results"],
            "messages": [{"role": "user", "content": "q"}]});
        let req = parse_request(ApiDialect::OpenaiChat, &body).unwrap();
        let v = build_request(ApiDialect::OpenaiResponses, &req, "up").unwrap();
        assert_eq!(
            v,
            json!({
                "model": "up",
                "input": [{"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "q"}]}],
                "stream": false,
                "store": false,
                "reasoning": {"effort": "high", "summary": "auto"},
                "include": ["reasoning.encrypted_content"]
            })
        );
    }

    #[test]
    fn effort_none_turns_budget_thinking_off_but_reaches_openai() {
        for e in ["none", " NONE ", "None"] {
            assert_eq!(thinking_budget(&json!({"effort": e})), None, "{e:?}");
        }
        // OpenAI reads `none` as "no reasoning": it is passed on.
        assert_eq!(
            thinking_effort(&json!({"effort": "none"})).as_deref(),
            Some("none")
        );
        let req = CanonicalRequest {
            thinking: Some(json!({"effort": "none"})),
            ..Default::default()
        };
        let body = gemini::build_request(&req, "gemini-2.5-pro").unwrap();
        assert!(
            body.pointer("/generationConfig/thinkingConfig").is_none(),
            "{body}"
        );
        assert_eq!(thinking_budget(&json!({"effort": "high"})), Some(16_000));
        assert_eq!(thinking_budget(&json!({"effort": "minimal"})), Some(512));
        assert_eq!(thinking_budget(&json!({})), None);
        assert_eq!(thinking_effort(&json!({})), None);
    }

    #[test]
    fn a_data_url_without_a_media_type_reaches_every_upstream_typed() {
        use base64::Engine;
        let png =
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        let chat = |url: String| {
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": url}}
            ]}]})
        };
        let responses = |url: String| {
            json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_text", "text": "what is this"},
                {"type": "input_image", "image_url": url}
            ]}]})
        };
        let anthropic = |url: String| {
            json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image", "source": {"type": "url", "url": url}}
            ]}]})
        };
        let clients: [(ApiDialect, &dyn Fn(String) -> Value); 3] = [
            (ApiDialect::OpenaiChat, &chat),
            (ApiDialect::OpenaiResponses, &responses),
            (ApiDialect::AnthropicMessages, &anthropic),
        ];
        for (client, body) in clients {
            let req = parse_request(client, &body(format!("data:;base64,{png}"))).unwrap();
            assert_eq!(req.check_image_urls(), Ok(()), "{client:?}");

            let a = build_request(ApiDialect::AnthropicMessages, &req, "claude-opus-5-5").unwrap();
            let img = &a["messages"][0]["content"][1];
            assert_eq!(img["type"], "image", "{client:?}: {a}");
            assert_eq!(img["source"]["media_type"], "image/png", "{client:?}: {a}");
            assert_eq!(img["source"]["data"], png.as_str(), "{client:?}");

            let g = build_request(ApiDialect::GeminiNative, &req, "gemini-2.5-pro").unwrap();
            let part = &g["contents"][0]["parts"][1]["inlineData"];
            assert_eq!(part["mimeType"], "image/png", "{client:?}: {g}");

            let o = build_request(ApiDialect::OpenaiChat, &req, "gpt-5").unwrap();
            let url = o["messages"][0]["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap_or_default();
            assert!(url.starts_with("data:image/png;base64,"), "{client:?}: {o}");

            // Bytes of no known image type are a clear client error, never an
            // empty type upstream.
            let req = parse_request(client, &body("data:;base64,AAAA".into())).unwrap();
            assert!(req.check_image_urls().is_err(), "{client:?}");
        }
    }

    #[test]
    fn every_data_url_left_as_a_url_is_refused_even_with_no_comma() {
        use crate::canonical::{ContentPart, ImageSource};
        let chat = |url: String| {
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": url}}
            ]}]})
        };
        let responses = |url: String| {
            json!({"model": "m", "input": [{"role": "user", "content": [
                {"type": "input_image", "image_url": url}
            ]}]})
        };
        let anthropic = |url: String| {
            json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": url}}
            ]}]})
        };
        let clients: [(ApiDialect, &dyn Fn(String) -> Value); 3] = [
            (ApiDialect::OpenaiChat, &chat),
            (ApiDialect::OpenaiResponses, &responses),
            (ApiDialect::AnthropicMessages, &anthropic),
        ];
        for (client, body) in clients {
            for url in [
                "data:image/png;base64",
                "  DATA:image/png;base64  ",
                "Data:",
                "data:image/png,not-base64",
            ] {
                let req = parse_request(client, &body(url.into())).unwrap();
                assert!(
                    matches!(
                        req.messages[0].content[0],
                        ContentPart::Image {
                            source: ImageSource::Url { .. }
                        }
                    ),
                    "{client:?} {url:?}"
                );
                assert!(req.check_image_urls().is_err(), "{client:?} {url:?}");
            }
            let req = parse_request(client, &body("data:image/png;base64".into())).unwrap();
            assert_eq!(
                req.check_image_urls(),
                Err("image data URL has no data".into()),
                "{client:?}"
            );
            // A real remote URL is still left to the prefetch.
            let req =
                parse_request(client, &body("https://example.com/data:x.png".into())).unwrap();
            assert_eq!(req.check_image_urls(), Ok(()), "{client:?}");
        }
    }

    #[test]
    fn adaptive_thinking_has_a_neutral_default_in_every_dialect() {
        let bare = json!({"adaptive": true});
        assert_eq!(thinking_budget(&bare), Some(6_000));
        assert_eq!(thinking_effort(&bare).as_deref(), Some("medium"));
        let low = json!({"adaptive": true, "effort": "low"});
        assert_eq!(thinking_budget(&low), Some(2_048));
        assert_eq!(thinking_effort(&low).as_deref(), Some("low"));
        let off = json!({"adaptive": false});
        assert_eq!(thinking_budget(&off), None);
        assert_eq!(thinking_effort(&off), None);
    }

    #[test]
    fn assembled_reduces_events() {
        let evs = vec![
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: Some("x".into()),
            },
            StreamEvent::ThinkingDelta { text: "hm".into() },
            StreamEvent::SignatureDelta {
                signature: "sig".into(),
            },
            StreamEvent::TextDelta { text: "he".into() },
            StreamEvent::TextDelta { text: "llo".into() },
            StreamEvent::ToolCallStart {
                id: "t1".into(),
                name: "f".into(),
            },
            StreamEvent::ToolCallDelta {
                id: "t1".into(),
                arguments: "{\"a\":1}".into(),
            },
            StreamEvent::Stop {
                reason: "tool_use".into(),
            },
        ];
        let a = Assembled::from_events(&evs);
        assert_eq!(a.parts.len(), 3);
        assert_eq!(
            a.parts[0],
            OutPart::Thinking {
                text: "hm".into(),
                signature: Some("sig".into())
            }
        );
        assert_eq!(a.parts[1], OutPart::Text("hello".into()));
        assert!(a.has_tool_calls());
    }

    #[test]
    fn assembled_keeps_refusals_and_raw_items() {
        let item = json!({"type": "custom_tool_call", "id": "ctc_1", "input": "ls"});
        let a = Assembled::from_events(&[
            StreamEvent::RefusalDelta {
                text: "I can't ".into(),
            },
            StreamEvent::RefusalDelta {
                text: "help.".into(),
            },
            StreamEvent::RawItem { item: item.clone() },
            StreamEvent::Progress,
        ]);
        assert_eq!(
            a.parts,
            vec![OutPart::Refusal("I can't help.".into()), OutPart::Raw(item)]
        );
        assert!(a.has_output());
        assert!(
            !Assembled::from_events(&[StreamEvent::RefusalDelta { text: "".into() }]).has_output()
        );
    }

    #[test]
    fn in_band_errors_name_an_invalid_request_and_keep_the_rest() {
        assert_eq!(
            in_band_error_type(ErrorKind::Invalid, "api_error"),
            "invalid_request_error"
        );
        for kind in [
            ErrorKind::Other,
            ErrorKind::Transient,
            ErrorKind::QuotaExhausted,
            ErrorKind::Auth,
            ErrorKind::CreditReservation,
            ErrorKind::CreditExhausted,
        ] {
            assert_eq!(in_band_error_type(kind, "upstream_error"), "upstream_error");
        }
    }

    #[test]
    fn sse_error_frames_are_dialect_native() {
        let parse = |b: Bytes| {
            let mut p = crate::sse::SseParser::new();
            let frames = p.push(&b);
            assert_eq!(frames.len(), 1, "{b:?}");
            assert!(p.finish().is_none());
            let f = frames.into_iter().next().unwrap();
            (f.event, serde_json::from_str::<Value>(&f.data).unwrap())
        };
        let (e, v) = parse(sse_error_frame(ApiDialect::AnthropicMessages, "cut"));
        assert_eq!(e.as_deref(), Some("error"));
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "api_error");
        assert_eq!(v["error"]["message"], "cut");
        let (e, v) = parse(sse_error_frame(ApiDialect::OpenaiChat, "cut"));
        assert_eq!(e, None);
        assert_eq!(v["error"]["type"], "upstream_error");
        assert_eq!(v["error"]["message"], "cut");
        let (e, v) = parse(sse_error_frame(ApiDialect::OpenaiResponses, "cut"));
        assert_eq!(e.as_deref(), Some("error"));
        assert_eq!(v["type"], "error");
        assert_eq!(v["code"], "upstream_error");
        assert!(v.get("sequence_number").is_none());
        let (e, v) = parse(sse_error_frame(ApiDialect::GeminiNative, "cut"));
        assert_eq!(e, None);
        assert_eq!(v["error"]["status"], "UNAVAILABLE");
        assert_eq!(v["error"]["code"], 503);
        assert_eq!(v["error"]["message"], "cut");
    }

    #[test]
    fn gemini_policy_reasons_are_refusals() {
        for r in [
            "content_filter",
            "SAFETY",
            "refusal",
            "PROHIBITED_CONTENT",
            "BLOCKLIST",
            "SPII",
            "RECITATION",
            "IMAGE_SAFETY",
            "IMAGE_PROHIBITED_CONTENT",
            "IMAGE_RECITATION",
        ] {
            assert_eq!(norm_stop(r), "refusal", "{r}");
        }
        assert_eq!(norm_stop("STOP"), "end_turn");
        assert_eq!(norm_stop("MAX_TOKENS"), "max_tokens");
    }

    fn content_free_refusal() -> Vec<StreamEvent> {
        vec![
            StreamEvent::MessageStart {
                id: Some("m1".into()),
                model: None,
            },
            StreamEvent::Usage {
                usage: Usage {
                    input_tokens: 9,
                    ..Default::default()
                },
            },
            StreamEvent::Stop {
                reason: "refusal".into(),
            },
        ]
    }

    #[test]
    fn content_free_refusal_assembles_for_every_client() {
        let evs = content_free_refusal();
        let a = assemble(ApiDialect::AnthropicMessages, "m", &evs);
        assert_eq!(a["stop_reason"], "refusal");
        assert_eq!(a["content"], json!([]));
        let c = assemble(ApiDialect::OpenaiChat, "m", &evs);
        assert_eq!(c["choices"][0]["finish_reason"], "content_filter");
        let r = assemble(ApiDialect::OpenaiResponses, "m", &evs);
        assert_eq!(r["status"], "incomplete");
        assert_eq!(r["incomplete_details"]["reason"], "content_filter");
    }

    #[test]
    fn content_free_refusal_streams_for_every_client() {
        let evs = content_free_refusal();
        let stream = |client: ApiDialect| {
            let mut w = writer_for_producer(client, "m", pill_router_core::ModelFamily::Claude);
            let mut s = String::new();
            for e in &evs {
                for b in w.write(e) {
                    s.push_str(&String::from_utf8_lossy(&b));
                }
            }
            for b in w.finish() {
                s.push_str(&String::from_utf8_lossy(&b));
            }
            crate::sse::SseParser::new()
                .push(s.as_bytes())
                .into_iter()
                .filter_map(|f| serde_json::from_str::<Value>(&f.data).ok())
                .collect::<Vec<Value>>()
        };
        let a = stream(ApiDialect::AnthropicMessages);
        assert!(
            a.iter()
                .any(|f| f["type"] == "message_delta" && f["delta"]["stop_reason"] == "refusal"),
            "{a:?}"
        );
        let c = stream(ApiDialect::OpenaiChat);
        assert!(
            c.iter()
                .any(|f| f["choices"][0]["finish_reason"] == "content_filter"),
            "{c:?}"
        );
        let r = stream(ApiDialect::OpenaiResponses);
        assert!(
            !r.iter().any(|f| f["type"] == "response.completed"),
            "{r:?}"
        );
        let done = r
            .iter()
            .find(|f| f["type"] == "response.incomplete")
            .expect("final response event");
        assert_eq!(done["response"]["status"], "incomplete");
        assert_eq!(
            done["response"]["incomplete_details"]["reason"],
            "content_filter"
        );
    }

    #[test]
    fn end_turn_responses_shape_is_unchanged() {
        let ok = assemble(
            ApiDialect::OpenaiResponses,
            "m",
            &[StreamEvent::Stop {
                reason: "end_turn".into(),
            }],
        );
        assert_eq!(ok["status"], "completed");
        assert!(ok.get("incomplete_details").is_none(), "{ok}");
    }

    fn kinds(client: ApiDialect, body: Value) -> Vec<&'static str> {
        media_kinds(client, &body).names()
    }

    #[test]
    fn chat_media_parts_are_detected_and_classified() {
        let body = json!({"messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": [
                {"type": "text", "text": "hi"},
                {"type": "image_url", "image_url": {"url": "https://x.invalid/a.png"}},
                {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}},
                {"type": "video_url", "video_url": {"url": "https://x.invalid/v.mp4"}},
                {"type": "file", "file": {"file_data": "data:application/pdf;base64,JVBERg==", "filename": "x.bin"}}
            ]}
        ]});
        assert_eq!(
            kinds(ApiDialect::OpenaiChat, body),
            vec!["image", "pdf", "audio", "video"]
        );
        // A file's kind: its data URL's MIME type, else its file name, else `file`.
        let file = |f: Value| {
            kinds(
                ApiDialect::OpenaiChat,
                json!({"messages": [{"role": "user", "content": [{"type": "file", "file": f}]}]}),
            )
        };
        assert_eq!(
            file(json!({"file_id": "f1", "filename": "a.pdf"})),
            vec!["pdf"]
        );
        assert_eq!(file(json!({"file_id": "f1"})), vec!["file"]);
        assert_eq!(
            file(json!({"file_data": "data:audio/mpeg;base64,SUQz"})),
            vec!["audio"]
        );
        // An image-typed file container is still a file: no translation or
        // harness keeps it, unlike an `image_url` part.
        assert_eq!(
            file(json!({"file_data": "data:image/png;base64,iVBORw0KGgo="})),
            vec!["file"]
        );
        assert_eq!(
            file(json!({"file_id": "f1", "filename": "x.png"})),
            vec!["file"]
        );
        // Text only: no media.
        assert!(
            kinds(
                ApiDialect::OpenaiChat,
                json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "x"}]}]})
            )
            .is_empty()
        );
    }

    #[test]
    fn responses_media_parts_are_detected_and_classified() {
        let body = json!({"input": [
            {"role": "user", "content": [
                {"type": "input_text", "text": "hi"},
                {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="},
                {"type": "input_file", "file_data": "data:application/pdf;base64,JVBERg==", "filename": "a.pdf"}
            ]},
            {"type": "function_call_output", "call_id": "c", "output": [
                {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
            ]},
            {"type": "input_file", "file_url": "https://x.invalid/clip.MOV?sig=1"}
        ]});
        assert_eq!(
            kinds(ApiDialect::OpenaiResponses, body),
            vec!["image", "pdf", "audio", "video"]
        );
        assert!(kinds(ApiDialect::OpenaiResponses, json!({"input": "just text"})).is_empty());
        assert_eq!(
            kinds(
                ApiDialect::OpenaiResponses,
                json!({"input": [{"role": "user", "content": [{"type": "input_file", "file_id": "f"}]}]})
            ),
            vec!["file"]
        );
        // An image-typed file container (by file name, URL or data URL) is
        // still a file, unlike an `input_image` part.
        for part in [
            json!({"type": "input_file", "file_id": "f", "filename": "x.png"}),
            json!({"type": "input_file", "file_url": "https://x.invalid/a.JPG"}),
            json!({"type": "input_file", "file_data": "data:image/png;base64,iVBORw0KGgo="}),
        ] {
            assert_eq!(
                kinds(
                    ApiDialect::OpenaiResponses,
                    json!({"input": [{"role": "user", "content": [part.clone()]}]})
                ),
                vec!["file"],
                "{part}"
            );
        }
    }

    #[test]
    fn anthropic_media_blocks_are_detected_and_classified() {
        let body = json!({"system": [{"type": "text", "text": "s"}], "messages": [
            {"role": "user", "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}},
                {"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
                ]}
            ]}
        ]});
        assert_eq!(
            kinds(ApiDialect::AnthropicMessages, body),
            vec!["image", "pdf"]
        );
        let doc = |src: Value| {
            kinds(
                ApiDialect::AnthropicMessages,
                json!({"messages": [{"role": "user", "content": [{"type": "document", "source": src}]}]}),
            )
        };
        assert_eq!(
            doc(json!({"type": "url", "url": "https://x.invalid/a"})),
            vec!["pdf"]
        );
        assert_eq!(
            doc(json!({"type": "text", "media_type": "text/plain", "data": "hi"})),
            vec!["file"]
        );
        assert_eq!(doc(json!({"type": "file", "file_id": "f"})), vec!["file"]);
        assert_eq!(
            doc(json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="})),
            vec!["file"]
        );
        // Non-media blocks keep today's behaviour: no media.
        assert!(
            kinds(
                ApiDialect::AnthropicMessages,
                json!({"messages": [{"role": "user", "content": [
                    {"type": "search_result", "source": "s", "title": "t", "content": []},
                    {"type": "redacted_thinking", "data": "x"}
                ]}]})
            )
            .is_empty()
        );
        // String content: no media.
        assert!(
            kinds(
                ApiDialect::AnthropicMessages,
                json!({"messages": [{"role": "user", "content": "hi"}]})
            )
            .is_empty()
        );
    }

    #[test]
    fn gemini_parts_are_classified_by_mime() {
        let body = json!({"contents": [{"role": "user", "parts": [
            {"text": "hi"},
            {"inlineData": {"mimeType": "image/jpeg", "data": "/9j/"}},
            {"inlineData": {"mimeType": "application/pdf", "data": "JVBERg=="}},
            {"inline_data": {"mime_type": "audio/ogg", "data": "T2dnUw=="}},
            {"fileData": {"mimeType": "video/mp4", "fileUri": "gs://b/v"}},
            {"fileData": {"mimeType": "text/csv", "fileUri": "gs://b/t"}}
        ]}]});
        assert_eq!(
            kinds(ApiDialect::GeminiNative, body),
            vec!["image", "pdf", "audio", "video", "file"]
        );
    }

    #[test]
    fn inline_bytes_count_decoded_base64_of_every_media_part() {
        // 8 base64 chars = 6 bytes; 12 chars with `==` padding = 7 bytes.
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAAAAAA"}},
            {"type": "input_audio", "input_audio": {"data": "AAAAAAAAAA==", "format": "wav"}},
            {"type": "image_url", "image_url": {"url": "https://x.invalid/remote.png"}}
        ]}]});
        let s = scan_media(ApiDialect::OpenaiChat, &body);
        assert_eq!(s.inline_bytes, 6 + 7);
        let anth = json!({"messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AAAA\nAAAA"}}
        ]}]});
        assert_eq!(
            scan_media(ApiDialect::AnthropicMessages, &anth).inline_bytes,
            6
        );
    }

    #[test]
    fn coded_error_bodies_keep_each_dialect_shape() {
        let a = error_body_with_code(
            ApiDialect::AnthropicMessages,
            "invalid_request_error",
            "c",
            "m",
        );
        assert_eq!(a["type"], "error");
        assert_eq!(a["error"]["type"], "invalid_request_error");
        assert_eq!(a["error"]["code"], "c");
        let o = error_body_with_code(ApiDialect::OpenaiChat, "invalid_request_error", "c", "m");
        assert_eq!(o["error"]["type"], "invalid_request_error");
        assert_eq!(o["error"]["code"], "c");
        assert_eq!(o["error"]["message"], "m");
    }

    /// The parsers read one tool call per turn into
    /// `CanonicalRequest::parallel_tool_calls`: chat and Responses a
    /// boolean `parallel_tool_calls` as sent (anything else is `None`),
    /// Anthropic the negation of a boolean
    /// `tool_choice.disable_parallel_tool_use`, whose raw choice is kept
    /// as sent.
    #[test]
    fn parsers_read_parallel_tool_calls() {
        let base = |d: ApiDialect| match d {
            ApiDialect::OpenaiResponses => json!({"model": "m", "input": "q"}),
            ApiDialect::AnthropicMessages => {
                json!({"model": "m", "max_tokens": 8, "messages": [{"role": "user", "content": "q"}]})
            }
            _ => json!({"model": "m", "messages": [{"role": "user", "content": "q"}]}),
        };
        for d in [ApiDialect::OpenaiChat, ApiDialect::OpenaiResponses] {
            for (v, want) in [
                (Some(json!(false)), Some(false)),
                (Some(json!(true)), Some(true)),
                (Some(json!("false")), None),
                (Some(json!(null)), None),
                (None, None),
            ] {
                let mut b = base(d);
                if let Some(v) = v {
                    b["parallel_tool_calls"] = v;
                }
                let req = parse_request(d, &b).unwrap();
                assert_eq!(req.parallel_tool_calls, want, "{d:?} {b}");
            }
        }
        let a = ApiDialect::AnthropicMessages;
        for (choice, want) in [
            (
                Some(json!({"type": "any", "disable_parallel_tool_use": true})),
                Some(false),
            ),
            (
                Some(json!({"type": "auto", "disable_parallel_tool_use": false})),
                Some(true),
            ),
            (
                Some(json!({"type": "auto", "disable_parallel_tool_use": "yes"})),
                None,
            ),
            (Some(json!({"type": "auto"})), None),
            (Some(json!("auto")), None),
            (None, None),
        ] {
            let mut b = base(a);
            if let Some(c) = &choice {
                b["tool_choice"] = c.clone();
            }
            let req = parse_request(a, &b).unwrap();
            assert_eq!(req.parallel_tool_calls, want, "{b}");
            assert_eq!(req.tool_choice, choice, "{b}");
        }
    }
}
