//! Serves subscription accounts to HTTP `/v1/*` clients through their official
//! ACP harness (the default, ACP-first execution path).
//!
//! The proxy picks the account and owns failover; this adapter runs one prompt
//! on exactly that account and maps ACP `session/update` notifications to
//! canonical stream events.

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use pill_router_acp::{ACCOUNT_GONE, AcpError, AcpRouter, PromptEvent, TurnUsage, TurnWishes};
use pill_router_core::modality::PromptCaps;
use pill_router_core::routing::{HarnessRejection, LockKind};
use pill_router_core::{AccountConfig, SubscriptionProvider};
use pill_router_proxy::canonical::{Role, Usage, harness_model_unknown};
use pill_router_proxy::dialect::media_wire::acp_block;
use pill_router_proxy::dialect::{self, BuildError};
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ContentPart, ErrorKind, ExecContext, ExecError, ImageSource,
    StreamEvent, SubscriptionBackend,
};

pub struct AcpBackend {
    acp: Arc<AcpRouter>,
}

impl AcpBackend {
    pub fn new(acp: Arc<AcpRouter>) -> Self {
        Self { acp }
    }
}

/// Flatten a canonical request into ACP prompt content blocks.
///
/// HTTP clients are stateless (every request carries the full transcript),
/// while an ACP session is stateful, so each request runs in a fresh harness
/// session that receives the transcript as its prompt.
///
/// A media part becomes an `audio` block (when the harness advertised
/// `audio`) or a `resource` blob (when it advertised `embeddedContext`),
/// never a `resource_link` it may ignore; any other is
/// [`BuildError::MediaUnmapped`] (the proxy skips the target), never
/// dropped. Remote media must have been fetched to inline bytes first.
/// A Responses stored prompt or conversation state has no ACP form:
/// [`BuildError::Invalid`], before any harness work (the router never
/// plans a harness for one).
///
/// Harnesses read commands from the prompt they are given (Claude Code from
/// the last text block, `codex-acp` from the first), so no block may start
/// like one: see [`label_command_like`]. An image URL that would (`/model x`,
/// but also a relative link such as `/files/a.png`) is sent as such a text
/// block instead of a `resource_link`, which `claude-agent-acp` would turn
/// into the bare URL as text. It is never refused: after a terse 429 on HTTP
/// OAuth the proxy takes a refusal here for that 429 and locks the account.
pub fn to_acp_prompt(req: &CanonicalRequest, caps: PromptCaps) -> Result<Vec<Value>, BuildError> {
    prompt_blocks(req, system_text(req), caps)
}

/// The request's system text, unless it is blank.
fn system_text(req: &CanonicalRequest) -> Option<&str> {
    req.system.as_deref().filter(|s| !s.trim().is_empty())
}

/// Whether the messages alone leave something in a Grok prompt: no blank text,
/// no prior reasoning, and no image link that
/// [`plain_prompt`](pill_router_acp::grok::plain_prompt) drops.
fn asks_grok(req: &CanonicalRequest) -> bool {
    let mut parts = req.messages.iter().flat_map(|m| &m.content);
    parts.any(|part| match part {
        ContentPart::Text { text } => !text.trim().is_empty(),
        ContentPart::Thinking { .. } => false,
        ContentPart::Image {
            source: ImageSource::Url { url },
        } => starts_like_command(url) || pill_router_acp::grok::is_web_link(url),
        _ => true,
    })
}

/// [`to_acp_prompt`] with `system` as the system text in the prompt (`None`
/// when the harness is given it another way).
fn prompt_blocks(
    req: &CanonicalRequest,
    system: Option<&str>,
    caps: PromptCaps,
) -> Result<Vec<Value>, BuildError> {
    if let Some(m) = dialect::responses_only_refusal(req) {
        return Err(BuildError::Invalid(m.into()));
    }
    let mut blocks = Vec::new();
    let mut text = String::new();
    if let Some(s) = system {
        text.push_str("<system>\n");
        text.push_str(s);
        text.push_str("\n</system>\n\n");
    }
    let multi_turn = req.messages.len() > 1;
    for m in &req.messages {
        if multi_turn {
            text.push_str(match m.role {
                Role::User => "<user>\n",
                Role::Assistant => "<assistant>\n",
            });
        }
        for part in &m.content {
            match part {
                ContentPart::Text { text: t } => {
                    text.push_str(t);
                    text.push('\n');
                }
                ContentPart::Image { source } => {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": std::mem::take(&mut text)}));
                    }
                    match source {
                        ImageSource::Base64 { media_type, data } => blocks
                            .push(json!({"type": "image", "mimeType": media_type, "data": data})),
                        // Labelled below, like any text.
                        ImageSource::Url { url } if starts_like_command(url) => {
                            blocks.push(json!({"type": "text", "text": url}));
                        }
                        ImageSource::Url { url } => blocks
                            .push(json!({"type": "resource_link", "uri": url, "name": "image"})),
                    }
                }
                ContentPart::Media {
                    kind,
                    source,
                    filename,
                } => {
                    let block = acp_block(*kind, source, filename.as_deref(), caps)?;
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": std::mem::take(&mut text)}));
                    }
                    blocks.push(block);
                }
                ContentPart::ToolUse { name, input, .. } => {
                    text.push_str(&format!("[tool call {name}: {input}]\n"));
                }
                ContentPart::ToolResult {
                    content, is_error, ..
                } => {
                    text.push_str(if *is_error {
                        "[tool error] "
                    } else {
                        "[tool result] "
                    });
                    text.push_str(content);
                    text.push('\n');
                }
                // Prior reasoning is provider-private; never replayed as prompt text.
                ContentPart::Thinking { .. } => {}
            }
        }
        if multi_turn {
            text.push_str(match m.role {
                Role::User => "</user>\n",
                Role::Assistant => "</assistant>\n",
            });
        }
    }
    if !text.trim().is_empty() || blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    label_command_like(&mut blocks);
    Ok(blocks)
}

/// The line put in front of a text block that would start with a command,
/// in the style of the `[tool result]` labels.
const TEXT_LABEL: &str = "[text]\n";

/// Put [`TEXT_LABEL`] in front of every text block a harness could take for
/// a command, inside the same block (a separate block would not stop it).
/// What the caller wrote is unchanged, and so is every other block.
fn label_command_like(blocks: &mut [Value]) {
    for b in blocks {
        if b["type"] == "text"
            && let Some(t) = b["text"].as_str()
            && starts_like_command(t)
        {
            b["text"] = json!(format!("{TEXT_LABEL}{t}"));
        }
    }
}

/// Whether the first visible character of `text` is `/`. What comes before
/// it is skipped more widely than any harness trims: `str::trim_start`
/// keeps U+FEFF, which JavaScript's `trim()` drops.
fn starts_like_command(text: &str) -> bool {
    text.chars()
        .find(|c| !(c.is_whitespace() || c.is_control() || is_format_char(*c)))
        == Some('/')
}

/// Unicode general category Cf: characters that show nothing of their own
/// (zero-width, direction marks, U+FEFF, soft hyphen, tags).
fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{ad}'
        | '\u{600}'..='\u{605}'
        | '\u{61c}'
        | '\u{6dd}'
        | '\u{70f}'
        | '\u{890}'..='\u{891}'
        | '\u{8e2}'
        | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{110bd}'
        | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}'
        | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0001}'
        | '\u{e0020}'..='\u{e007f}'
    )
}

/// A usable image MIME type (`image/<subtype>`), lowercased; anything else
/// falls back to PNG so non-image payloads never become image data URLs.
fn image_mime(m: Option<&str>) -> String {
    m.map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| m.strip_prefix("image/").is_some_and(|sub| !sub.is_empty()))
        .unwrap_or_else(|| "image/png".to_string())
}

/// One ACP image content block (`{"type":"image","data":..,"mimeType":..}`)
/// as an image event; blocks without data are dropped.
fn image_block(c: &Value) -> Option<StreamEvent> {
    let data = c
        .get("data")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())?;
    Some(StreamEvent::ImageOutput {
        media_type: image_mime(c.get("mimeType").and_then(Value::as_str)),
        data: data.to_string(),
    })
}

/// Images a tool call carries (e.g. a harness `generate_image` tool), from
/// its `content` array: ACP `{"type":"content","content":{..image..}}`
/// entries and bare image blocks.
fn tool_call_images(update: &Value) -> Vec<StreamEvent> {
    let Some(items) = update.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item.get("type").and_then(Value::as_str) {
            Some("content") => item
                .get("content")
                .filter(|c| c.get("type").and_then(Value::as_str) == Some("image"))
                .and_then(image_block),
            Some("image") => image_block(item),
            _ => None,
        })
        .collect()
}

/// Digest of one image, length-prefixed per field so distinct
/// `(media_type, data)` pairs never frame the same bytes.
fn image_digest(media_type: &str, data: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in [media_type, data] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().into()
}

/// Maps one prompt's ACP `session/update` payloads to canonical events.
///
/// Chat mapping (the default) takes text, thoughts and images from agent
/// message chunks only. Image mapping also takes the images a harness tool
/// call produced (`tool_call` / `tool_call_update`, as `/v1/images/generations`
/// needs), and emits each distinct image once per prompt: ACP resends a tool
/// call's whole `content` array on every update, and a harness may repeat the
/// same image under another tool call or in its reply.
#[derive(Debug, Default)]
pub struct UpdateMapper {
    tool_images: bool,
    seen: HashSet<[u8; 32]>,
}

impl UpdateMapper {
    /// Chat mapping: tool-call images are ignored.
    pub fn chat() -> Self {
        Self::default()
    }

    /// Image-generation mapping: tool-call and message images, each distinct
    /// image once.
    pub fn images() -> Self {
        Self {
            tool_images: true,
            seen: HashSet::new(),
        }
    }

    pub fn map(&mut self, update: &Value) -> Vec<StreamEvent> {
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return Vec::new();
        };
        if matches!(kind, "tool_call" | "tool_call_update") {
            if !self.tool_images {
                return Vec::new();
            }
            return tool_call_images(update)
                .into_iter()
                .filter(|ev| self.first_seen(ev))
                .collect();
        }
        let content = update.get("content");
        let ctype = content.and_then(|c| c.get("type")).and_then(Value::as_str);
        let text = || {
            content
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        let ev = match (kind, ctype) {
            ("agent_message_chunk", Some("text")) => {
                text().map(|text| StreamEvent::TextDelta { text })
            }
            ("agent_thought_chunk", Some("text")) => {
                text().map(|text| StreamEvent::ThinkingDelta { text })
            }
            ("agent_message_chunk", Some("image")) => content
                .and_then(image_block)
                .filter(|ev| !self.tool_images || self.first_seen(ev)),
            _ => None,
        };
        ev.into_iter().collect()
    }

    /// Whether `ev` is not an image already emitted by this mapper.
    fn first_seen(&mut self, ev: &StreamEvent) -> bool {
        match ev {
            StreamEvent::ImageOutput { media_type, data } => {
                self.seen.insert(image_digest(media_type, data))
            }
            _ => true,
        }
    }
}

/// Map one ACP `session/update` payload to canonical chat events.
pub fn map_updates(update: &Value) -> Vec<StreamEvent> {
    UpdateMapper::chat().map(update)
}

/// The first canonical chat event of one ACP `session/update` payload.
pub fn map_update(update: &Value) -> Option<StreamEvent> {
    map_updates(update).into_iter().next()
}

/// What a client that left its reply unread is told once it reads again.
const CALLER_STALLED: &str = "the reply was not read in time and was cut short; retry";

/// Map one prompt's ACP events to the canonical stream (after the
/// `MessageStart` head), with one mapper for the whole stream.
pub fn map_prompt_events<S>(events: S, mapper: UpdateMapper) -> CanonicalStream
where
    S: futures::Stream<Item = PromptEvent> + Send + 'static,
{
    map_prompt_events_for(events, mapper, Vec::new())
}

/// [`map_prompt_events`] for a turn on `model_ids` (the routed and the
/// requested name): a turn error that names one of them as unknown
/// ([`harness_model_unknown`]) becomes [`ExecError::ModelUnsupported`], so
/// the proxy locks only the (account, model) pair, never the account. Its
/// message names only the requested model (the last id).
pub fn map_prompt_events_for<S>(
    events: S,
    mut mapper: UpdateMapper,
    model_ids: Vec<String>,
) -> CanonicalStream
where
    S: futures::Stream<Item = PromptEvent> + Send + 'static,
{
    events
        .flat_map(move |ev| {
            let out: Vec<Result<StreamEvent, ExecError>> = match ev {
                PromptEvent::Update(u) => mapper.map(&u).into_iter().map(Ok).collect(),
                PromptEvent::Done {
                    stop_reason: r,
                    usage: used,
                    ..
                } => used
                    .map(|u| StreamEvent::Usage { usage: usage(u) })
                    .into_iter()
                    .chain([StreamEvent::Stop {
                        reason: stop_reason(&r),
                    }])
                    .map(Ok)
                    .collect(),
                PromptEvent::Error {
                    needs_signin: true,
                    message,
                    ..
                } => vec![Err(ExecError::Auth(message))],
                // About the prompt, like an upstream's content-policy
                // refusal: the proxy answers it and tries no other target.
                PromptEvent::Error {
                    refused: true,
                    message,
                    ..
                } => vec![Ok(StreamEvent::Error {
                    kind: ErrorKind::Invalid,
                    message,
                })],
                PromptEvent::Error {
                    lock_kind: Some(kind),
                    resets_at,
                    ..
                } => vec![Err(limit_error(kind, resets_at))],
                PromptEvent::Error { quota: true, .. } => {
                    vec![Err(ExecError::QuotaExhausted { reset_at: None })]
                }
                PromptEvent::Error { message, .. } => {
                    let ids: Vec<&str> = model_ids.iter().map(String::as_str).collect();
                    match ids.last() {
                        Some(requested) if harness_model_unknown(&message, &ids) => {
                            // Read from the harness's own words, which the
                            // client-safe message drops.
                            let rejection = HarnessRejection::classify(&message);
                            vec![Err(ExecError::ModelUnsupported(
                                format!("harness does not know model `{requested}`"),
                                rejection,
                            ))]
                        }
                        _ => vec![Ok(StreamEvent::Error {
                            kind: ErrorKind::Transient,
                            message,
                        })],
                    }
                }
                PromptEvent::CallerStalled => vec![Ok(StreamEvent::Error {
                    kind: ErrorKind::CallerStalled,
                    message: CALLER_STALLED.into(),
                })],
            };
            futures::stream::iter(out)
        })
        .boxed()
}

/// Lower the attempt's reported speed when `ev` is a `config_option_update`
/// whose speed option reads slower than the speed reported so far (nothing
/// when no speed was reported: none was asked for).
fn lower_speed_on_update(slot: &pill_router_proxy::backend::SpeedSlot, ev: &PromptEvent) {
    if let PromptEvent::Update(u) = ev
        && let Some(reads) = pill_router_acp::speed::update_speed(u)
        && let Some(was) = slot.get()
        && pill_router_acp::speed::slower(reads, was)
    {
        slot.set(reads);
    }
}

/// A typed harness limit as the proxy's lock decision.
fn limit_error(kind: LockKind, resets_at: Option<DateTime<Utc>>) -> ExecError {
    match kind {
        LockKind::Hard => ExecError::QuotaExhausted {
            reset_at: resets_at,
        },
        LockKind::Transient => ExecError::RateLimited {
            retry_at: resets_at,
        },
    }
}

/// A harness's own count of its turn as the proxy's usage. Harnesses do not
/// say how long a cache write is kept, so the TTL split stays unknown.
fn usage(u: TurnUsage) -> Usage {
    Usage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        reasoning_tokens: u.thought_tokens,
        cache_read_tokens: u.cache_read_tokens,
        cache_write_tokens: u.cache_write_tokens,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
    }
}

fn stop_reason(acp: &str) -> String {
    match acp {
        "max_tokens" => "max_tokens".into(),
        "refusal" => "refusal".into(),
        "cancelled" => "cancelled".into(),
        _ => "end_turn".into(),
    }
}

/// A prompt that could not be built as the proxy's decision: unmapped media
/// is a skip (no lock), anything else the client's error.
fn build_exec_error(e: BuildError) -> ExecError {
    match e {
        BuildError::MediaUnmapped { kind } => ExecError::MediaUnsupported(kind.as_str().into()),
        BuildError::Invalid(m) => ExecError::Client(m),
    }
}

/// A harness failure before the turn as the proxy's decision.
fn acp_exec_error(e: AcpError) -> ExecError {
    match e {
        AcpError::Quota {
            kind, resets_at, ..
        } => limit_error(kind, resets_at),
        // The account is at its concurrent session limit: the proxy
        // moves to the next account without locking this one.
        e @ AcpError::AtCapacity(_) => ExecError::Busy(e.to_string()),
        // Removed while its session was opened: nothing to lock. The error's
        // own text names the account.
        AcpError::AccountRemoved { .. } => ExecError::Busy(ACCOUNT_GONE.into()),
        // The harness rejected the model: scoped to (account, model).
        AcpError::ModelUnsupported(m, rejection) => ExecError::ModelUnsupported(m, rejection),
        // Only for a Grok account. The error's own text names the account.
        AcpError::NeedsSignin { reason, .. } => {
            ExecError::Auth(format!("account needs sign-in: {reason}"))
        }
        other => ExecError::Transient(other.to_string()),
    }
}

impl AcpBackend {
    /// Run one prompt on exactly `account`, mapping its updates with `mapper`.
    async fn run(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
        mapper: UpdateMapper,
    ) -> Result<CanonicalStream, ExecError> {
        // ACP harnesses run their own tools; the HTTP bridge has no channel to
        // call back into client-side tools, so this target is skipped (the
        // proxy fails over to a tools-capable API tier, or answers 400).
        if !req.tools.is_empty() {
            return Err(ExecError::Unsupported(
                pill_router_proxy::backend::CLIENT_TOOLS_UNSUPPORTED.into(),
            ));
        }
        // Media blocks need the capabilities the account's harness
        // advertised at `initialize`. Known ones decide before any harness
        // work: a part they cannot carry is a skip (no lock). Unknown ones
        // (a cold harness) never refuse media the harness may take: the
        // session opens first, starting the harness, and the prompt is
        // built from what that harness advertised (still a skip if it
        // cannot carry the part).
        let known = self.acp.pool().prompt_caps().get(&account.id);
        // Grok takes a system text inside the prompt for an injection, and
        // follows it as its session's rules. With nothing else to ask, it is
        // the prompt.
        let (system, rules) = match account.provider {
            SubscriptionProvider::Grok if asks_grok(req) => (None, system_text(req)),
            _ => (system_text(req), None),
        };
        let built = prompt_blocks(req, system, known.unwrap_or_default());
        let wishes = TurnWishes {
            speed: ctx.speed,
            effort: req.reasoning_effort(),
            rules: rules.map(str::to_string),
        };
        let (events, speed_used) = match built {
            Err(BuildError::MediaUnmapped { .. }) if known.is_none() => self
                .acp
                .run_built_prompt_on_account_as_wished(
                    &account.id,
                    &ctx.model,
                    &ctx.requested_model,
                    wishes,
                    |caps| prompt_blocks(req, system, caps),
                )
                .await
                .map_err(acp_exec_error)?
                .map_err(build_exec_error)?,
            built => {
                let prompt = built.map_err(build_exec_error)?;
                self.acp
                    .run_prompt_on_account_as_wished(
                        &account.id,
                        &ctx.model,
                        &ctx.requested_model,
                        wishes,
                        prompt,
                    )
                    .await
                    .map_err(acp_exec_error)?
            }
        };
        // The speed the harness session runs at, for the reply's headers.
        if let Some(used) = speed_used {
            ctx.speed_used.set(used);
        }
        let model = ctx.requested_model.clone();
        let head = futures::stream::once(async move {
            Ok(StreamEvent::MessageStart {
                id: None,
                model: Some(model),
            })
        });
        // A harness that turns its speed down before any output (Claude
        // Code refusing fast mode) is reported at the slower speed: the
        // engine reads the slot when the reply commits.
        let slot = ctx.speed_used.clone();
        let events = events.inspect(move |ev| lower_speed_on_update(&slot, ev));
        let body = map_prompt_events_for(
            events,
            mapper,
            vec![ctx.model.clone(), ctx.requested_model.clone()],
        );
        Ok(head.chain(body).boxed())
    }
}

#[async_trait]
impl SubscriptionBackend for AcpBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.run(account, req, ctx, UpdateMapper::chat()).await
    }

    async fn execute_images(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.run(account, req, ctx, UpdateMapper::images()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_proxy::{CanonMessage, MediaKind, MediaSource};

    #[test]
    fn prompt_flattening() {
        let req = CanonicalRequest {
            model: "m".into(),
            system: Some("be brief".into()),
            messages: vec![
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Text { text: "hi".into() }],
                },
                CanonMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: "secret reasoning".into(),
                            signature: Some("sig".into()),
                        },
                        ContentPart::Text {
                            text: "hello".into(),
                        },
                    ],
                },
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Image {
                        source: ImageSource::Base64 {
                            media_type: "image/png".into(),
                            data: "AAAA".into(),
                        },
                    }],
                },
            ],
            max_tokens: None,
            temperature: None,
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            thinking: None,
            extra: Default::default(),
            origin: None,
        };
        let blocks = to_acp_prompt(&req, PromptCaps::default()).unwrap();
        let all = serde_json::to_string(&blocks).unwrap();
        assert!(all.contains("be brief") && all.contains("<assistant>") && all.contains("hello"));
        assert!(!all.contains("secret reasoning"));
        assert!(blocks.iter().any(|b| b["type"] == "image"));
    }

    fn user(content: Vec<ContentPart>) -> CanonMessage {
        CanonMessage {
            role: Role::User,
            content,
        }
    }

    fn text_part(t: &str) -> ContentPart {
        ContentPart::Text { text: t.into() }
    }

    fn png() -> ContentPart {
        ContentPart::Image {
            source: ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            },
        }
    }

    fn prompt_of(system: Option<&str>, messages: Vec<CanonMessage>) -> Vec<Value> {
        let req = CanonicalRequest {
            system: system.map(Into::into),
            messages,
            ..Default::default()
        };
        to_acp_prompt(&req, PromptCaps::default()).unwrap()
    }

    #[test]
    fn a_text_block_never_starts_with_a_command() {
        let image = json!({"type": "image", "mimeType": "image/png", "data": "AAAA"});
        for lead in [
            "",
            " ",
            "\n\t ",
            "\u{feff}",
            "\u{200b}\u{2060}",
            "\u{0}\u{1b}",
            "\u{a0}\u{2028}",
            "\u{202e} \u{feff}\n",
            "\u{ad}\u{e0020}",
        ] {
            let cmd = format!("{lead}/model x");
            let labelled = json!({"type": "text", "text": format!("[text]\n{cmd}\n")});
            assert_eq!(
                prompt_of(None, vec![user(vec![text_part(&cmd)])]),
                std::slice::from_ref(&labelled),
                "{lead:?}"
            );
            // After an image; and before one, where a harness reading the
            // first block looks.
            assert_eq!(
                prompt_of(None, vec![user(vec![png(), text_part(&cmd)])]),
                [image.clone(), labelled.clone()],
                "{lead:?}"
            );
            assert_eq!(
                prompt_of(
                    None,
                    vec![user(vec![text_part(&cmd), png(), text_part(&cmd)])]
                ),
                [labelled.clone(), image.clone(), labelled],
                "{lead:?}"
            );
            // A later turn's block, cut in two by its image.
            assert_eq!(
                prompt_of(
                    None,
                    vec![
                        user(vec![text_part("look")]),
                        user(vec![png(), text_part(&cmd)])
                    ]
                ),
                [
                    json!({"type": "text", "text": "<user>\nlook\n</user>\n<user>\n"}),
                    image.clone(),
                    json!({"type": "text", "text": format!("[text]\n{cmd}\n</user>\n")}),
                ],
                "{lead:?}"
            );
        }
    }

    #[test]
    fn a_question_starting_with_a_path_only_gains_the_label() {
        assert_eq!(
            prompt_of(
                None,
                vec![user(vec![text_part("/etc/hosts - what is this?")])]
            ),
            [json!({"type": "text", "text": "[text]\n/etc/hosts - what is this?\n"})]
        );
    }

    #[test]
    fn ordinary_prompts_are_unchanged() {
        for t in [
            "what is in /etc/hosts?",
            "either/or",
            "see @/etc/hosts and @scope/pkg, or mail a@b.test",
            "@/etc/hosts",
            "#!/bin/sh\n/usr/bin/true\n",
            "```\n/model x\n```",
            "text\n/model x",
            "\u{feff}hello",
            "  indented",
            "-/model x",
            "\u{2044}model x",
            "",
        ] {
            assert_eq!(
                prompt_of(None, vec![user(vec![text_part(t)])]),
                [json!({"type": "text", "text": format!("{t}\n")})],
                "{t:?}"
            );
        }
        // A system prompt or an earlier turn already leads the block.
        assert_eq!(
            prompt_of(Some("/be brief"), vec![user(vec![text_part("/model x")])]),
            [json!({"type": "text", "text": "<system>\n/be brief\n</system>\n\n/model x\n"})]
        );
        assert_eq!(
            prompt_of(
                None,
                vec![
                    user(vec![text_part("hi")]),
                    user(vec![text_part("/model x")])
                ]
            ),
            [json!({"type": "text", "text": "<user>\nhi\n</user>\n<user>\n/model x\n</user>\n"})]
        );
    }

    #[test]
    fn an_image_link_that_would_read_as_a_command_is_labelled_text() {
        let link = |url: &str| {
            prompt_of(
                None,
                vec![user(vec![
                    text_part("look"),
                    ContentPart::Image {
                        source: ImageSource::Url { url: url.into() },
                    },
                    text_part("closely"),
                ])],
            )
        };
        let text = |t: &str| json!({"type": "text", "text": t});
        for url in [
            "/model x",
            " \n/plugin list",
            "\u{feff}/mcp",
            "/files/a.png",
            "//x.test/a.png",
        ] {
            assert_eq!(
                link(url),
                [
                    text("look\n"),
                    text(&format!("[text]\n{url}")),
                    text("closely\n")
                ],
                "{url:?}"
            );
        }
    }

    #[test]
    fn any_other_image_link_stays_a_resource_link() {
        for url in [
            "https://x.test/a.png",
            "https://x.test/a%20b.png?q=/model&r=1#/x",
            "http://x.test/a.png",
            "files/a.png",
        ] {
            let blocks = prompt_of(
                None,
                vec![user(vec![ContentPart::Image {
                    source: ImageSource::Url { url: url.into() },
                }])],
            );
            assert_eq!(
                blocks,
                [json!({"type": "resource_link", "uri": url, "name": "image"})]
            );
        }
    }

    #[test]
    fn update_mapping() {
        let t = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "x"}});
        assert_eq!(
            map_update(&t),
            Some(StreamEvent::TextDelta { text: "x".into() })
        );
        let th = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "y"}});
        assert_eq!(
            map_update(&th),
            Some(StreamEvent::ThinkingDelta { text: "y".into() })
        );
        assert_eq!(map_update(&json!({"sessionUpdate": "plan"})), None);
        assert!(map_updates(&json!({"content": {"type": "text", "text": "x"}})).is_empty());
        // Empty text chunks emit nothing.
        let empty = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": ""}});
        assert!(map_updates(&empty).is_empty());
    }

    fn img(media_type: &str, data: &str) -> StreamEvent {
        StreamEvent::ImageOutput {
            media_type: media_type.into(),
            data: data.into(),
        }
    }

    #[test]
    fn message_chunk_image_mapping() {
        let u = json!({"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "image", "data": "QUJD", "mimeType": "image/webp"}});
        assert_eq!(map_updates(&u), vec![img("image/webp", "QUJD")]);
        assert_eq!(map_update(&u), Some(img("image/webp", "QUJD")));
        let no_mime = json!({"sessionUpdate": "agent_message_chunk",
                             "content": {"type": "image", "data": "QUJD"}});
        assert_eq!(map_update(&no_mime), Some(img("image/png", "QUJD")));
        for blank in ["", "   ", "\n\t"] {
            let no_data = json!({"sessionUpdate": "agent_message_chunk",
                                 "content": {"type": "image", "data": blank}});
            assert_eq!(map_update(&no_data), None, "{blank:?}");
        }
        // Data is stored trimmed.
        let padded = json!({"sessionUpdate": "agent_message_chunk",
                            "content": {"type": "image", "data": " QUJD\n"}});
        assert_eq!(map_update(&padded), Some(img("image/png", "QUJD")));
    }

    #[test]
    fn image_mime_types_must_be_images() {
        let chunk = |mime: Value| {
            map_update(&json!({"sessionUpdate": "agent_message_chunk",
                               "content": {"type": "image", "data": "QUJD", "mimeType": mime}}))
        };
        assert_eq!(chunk(json!("image/jpeg")), Some(img("image/jpeg", "QUJD")));
        assert_eq!(
            chunk(json!(" IMAGE/WebP ")),
            Some(img("image/webp", "QUJD"))
        );
        assert_eq!(
            chunk(json!("image/svg+xml")),
            Some(img("image/svg+xml", "QUJD"))
        );
        for bad in [
            json!("text/html"),
            json!("image/"),
            json!("application/octet-stream"),
            json!(""),
            json!(7),
        ] {
            assert_eq!(chunk(bad.clone()), Some(img("image/png", "QUJD")), "{bad}");
        }
    }

    /// A `generate_image` tool's output: ACP content-wrapped and bare blocks.
    fn tool_update(kind: &str, id: &str, status: &str, content: Value) -> Value {
        json!({"sessionUpdate": kind, "toolCallId": id, "status": status, "content": content})
    }

    #[test]
    fn tool_call_update_images() {
        let u = tool_update(
            "tool_call_update",
            "call_1",
            "completed",
            json!([
                {"type": "content", "content": {"type": "text", "text": "Generated an image"}},
                {"type": "content", "content": {"type": "image", "data": "AAAA", "mimeType": "image/jpeg"}},
                {"type": "content", "content": {"type": "image", "data": "BBBB"}},
                {"type": "image", "data": "CCCC", "mimeType": "image/svg+xml"},
                {"type": "image", "data": ""},
                {"type": "image", "data": "  "},
                {"type": "content", "content": {"type": "image"}},
                {"type": "content", "content": {"type": "image", "data": "DDDD", "mimeType": "text/html"}},
                {"type": "diff", "path": "a.txt", "newText": "x"}
            ]),
        );
        assert_eq!(
            UpdateMapper::images().map(&u),
            vec![
                img("image/jpeg", "AAAA"),
                img("image/png", "BBBB"),
                img("image/svg+xml", "CCCC"),
                img("image/png", "DDDD"),
            ]
        );
    }

    #[test]
    fn chat_mapping_ignores_tool_call_images() {
        let image = json!([{"type": "image", "data": "AAAA", "mimeType": "image/png"}]);
        for u in [
            tool_update("tool_call", "c1", "completed", image.clone()),
            tool_update("tool_call_update", "c1", "completed", image.clone()),
        ] {
            assert!(map_updates(&u).is_empty(), "{u}");
            assert_eq!(map_update(&u), None, "{u}");
            assert!(UpdateMapper::chat().map(&u).is_empty(), "{u}");
        }
    }

    #[test]
    fn tool_calls_without_images_map_to_nothing() {
        for u in [
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "in_progress"}),
            json!({"sessionUpdate": "tool_call_update", "content": "not an array"}),
            json!({"sessionUpdate": "tool_call_update", "content": []}),
            json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "generate_image"}),
            tool_update(
                "tool_call_update",
                "c",
                "completed",
                json!([{"type": "content", "content": {"type": "text", "text": "done"}}]),
            ),
        ] {
            assert!(UpdateMapper::images().map(&u).is_empty(), "{u}");
        }
    }

    #[test]
    fn initial_tool_call_with_completed_image_is_extracted() {
        let u = tool_update(
            "tool_call",
            "call_1",
            "completed",
            json!([{"type": "content", "content": {"type": "image", "data": "AAAA", "mimeType": "image/webp"}}]),
        );
        assert_eq!(
            UpdateMapper::images().map(&u),
            vec![img("image/webp", "AAAA")]
        );
    }

    #[test]
    fn resent_tool_call_images_are_emitted_once() {
        let mut m = UpdateMapper::images();
        let a = json!({"type": "image", "data": "AAAA", "mimeType": "image/png"});
        let b = json!({"type": "content", "content": {"type": "image", "data": "BBBB", "mimeType": "image/png"}});
        let text = json!({"type": "content", "content": {"type": "text", "text": "done"}});
        // Started with the first image, updated with both (ACP replaces the
        // whole content array), completed with both again.
        assert_eq!(
            m.map(&tool_update(
                "tool_call",
                "call_1",
                "in_progress",
                json!([a])
            )),
            vec![img("image/png", "AAAA")]
        );
        assert_eq!(
            m.map(&tool_update(
                "tool_call_update",
                "call_1",
                "in_progress",
                json!([a, b])
            )),
            vec![img("image/png", "BBBB")]
        );
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_1",
                "completed",
                json!([a, b, text])
            ))
            .is_empty()
        );
        // The same image from a different tool call is not emitted again.
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_2",
                "completed",
                json!([a])
            ))
            .is_empty()
        );
        // A fresh mapper (a new request) starts over.
        assert_eq!(
            UpdateMapper::images().map(&tool_update(
                "tool_call_update",
                "call_1",
                "completed",
                json!([a])
            )),
            vec![img("image/png", "AAAA")]
        );
    }

    #[test]
    fn distinct_images_in_one_tool_call_are_all_emitted() {
        let mut m = UpdateMapper::images();
        let u = tool_update(
            "tool_call_update",
            "call_1",
            "completed",
            json!([
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "image", "data": "AAAA", "mimeType": "image/jpeg"},
                {"type": "image", "data": "BBBB", "mimeType": "image/png"}
            ]),
        );
        assert_eq!(
            m.map(&u),
            vec![
                img("image/png", "AAAA"),
                img("image/jpeg", "AAAA"),
                img("image/png", "BBBB"),
            ]
        );
    }

    #[test]
    fn image_mode_dedupes_across_tool_calls_and_message_chunks() {
        let mut m = UpdateMapper::images();
        let a = json!({"type": "image", "data": "AAAA", "mimeType": "image/png"});
        let chunk = |data: &str, mime: &str| {
            json!({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "image", "data": data, "mimeType": mime}})
        };
        assert_eq!(
            m.map(&tool_update(
                "tool_call",
                "call_1",
                "in_progress",
                json!([a])
            )),
            vec![img("image/png", "AAAA")]
        );
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_1",
                "completed",
                json!([a])
            ))
            .is_empty()
        );
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_2",
                "completed",
                json!([a])
            ))
            .is_empty()
        );
        // The reply echoing the tool's image (padded data, upper-case MIME).
        assert!(m.map(&chunk(" AAAA\n", "IMAGE/PNG")).is_empty());
        // A new image in the reply is emitted once, then also seen by tools.
        assert_eq!(
            m.map(&chunk("BBBB", "image/png")),
            vec![img("image/png", "BBBB")]
        );
        assert!(m.map(&chunk("BBBB", "image/png")).is_empty());
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_3",
                "completed",
                json!([{"type": "image", "data": "BBBB", "mimeType": "image/png"}])
            ))
            .is_empty()
        );
        // Same bytes under another MIME type are another image.
        assert_eq!(
            m.map(&chunk("AAAA", "image/jpeg")),
            vec![img("image/jpeg", "AAAA")]
        );
    }

    #[test]
    fn chat_mode_keeps_repeated_message_images() {
        let mut m = UpdateMapper::chat();
        let u = json!({"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "image", "data": "AAAA", "mimeType": "image/png"}});
        assert_eq!(m.map(&u), vec![img("image/png", "AAAA")]);
        assert_eq!(m.map(&u), vec![img("image/png", "AAAA")]);
        assert!(
            m.map(&tool_update(
                "tool_call_update",
                "call_1",
                "completed",
                json!([{"type": "image", "data": "BBBB", "mimeType": "image/png"}])
            ))
            .is_empty()
        );
    }

    #[test]
    fn image_digest_framing_is_unambiguous() {
        assert_ne!(image_digest("ab", "c"), image_digest("a", "bc"));
        assert_ne!(image_digest("", "x"), image_digest("x", ""));
        assert_eq!(image_digest("a", "b"), image_digest("a", "b"));
    }

    fn prompt_events() -> Vec<PromptEvent> {
        let image = json!([{"type": "content",
                            "content": {"type": "image", "data": "AAAA", "mimeType": "image/png"}}]);
        vec![
            PromptEvent::Update(json!({"sessionUpdate": "agent_message_chunk",
                                       "content": {"type": "text", "text": "drawing"}})),
            PromptEvent::Update(tool_update("tool_call", "c1", "in_progress", image.clone())),
            PromptEvent::Update(tool_update("tool_call_update", "c1", "completed", image)),
            PromptEvent::Done {
                stop_reason: "end_turn".into(),
                account_id: "a".into(),
                usage: None,
            },
        ]
    }

    #[test]
    fn a_slower_speed_update_lowers_the_reported_speed() {
        let slot = pill_router_proxy::backend::SpeedSlot::default();
        let upd = |current: &str| {
            PromptEvent::Update(
                json!({"sessionUpdate": "config_option_update", "configOptions": [
                {"id": "fast", "category": "speed", "type": "select", "currentValue": current,
                 "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}]}),
            )
        };
        // No speed asked for: nothing reported, nothing lowered.
        lower_speed_on_update(&slot, &upd("off"));
        assert_eq!(slot.get(), None);
        slot.set("fast");
        // Faster or the same: unchanged; other updates: unchanged.
        lower_speed_on_update(&slot, &upd("on"));
        lower_speed_on_update(
            &slot,
            &PromptEvent::Update(json!({"sessionUpdate": "notice", "severity": "warning",
                "title": "Fast mode turned off"})),
        );
        assert_eq!(slot.get(), Some("fast"));
        lower_speed_on_update(&slot, &upd("off"));
        assert_eq!(slot.get(), Some("standard"));
        // Never raised again.
        lower_speed_on_update(&slot, &upd("on"));
        assert_eq!(slot.get(), Some("standard"));
    }

    async fn collect(mapper: UpdateMapper) -> Vec<StreamEvent> {
        map_prompt_events(futures::stream::iter(prompt_events()), mapper)
            .map(|r| r.expect("no stream error"))
            .collect()
            .await
    }

    #[tokio::test]
    async fn chat_stream_never_carries_tool_call_images() {
        // Chat (`execute`) must not turn tool output into assistant images.
        assert_eq!(
            collect(UpdateMapper::chat()).await,
            vec![
                StreamEvent::TextDelta {
                    text: "drawing".into()
                },
                StreamEvent::Stop {
                    reason: "end_turn".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn image_stream_carries_each_tool_call_image_once() {
        // Image generation (`execute_images`) gets the tool's image, once.
        assert_eq!(
            collect(UpdateMapper::images()).await,
            vec![
                StreamEvent::TextDelta {
                    text: "drawing".into()
                },
                img("image/png", "AAAA"),
                StreamEvent::Stop {
                    reason: "end_turn".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn reported_usage_comes_once_just_before_the_stop() {
        let done = PromptEvent::Done {
            stop_reason: "end_turn".into(),
            account_id: "a".into(),
            usage: Some(TurnUsage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: 3,
                cache_write_tokens: 4,
                thought_tokens: 5,
            }),
        };
        let evs: Vec<StreamEvent> =
            map_prompt_events(futures::stream::iter([done]), UpdateMapper::chat())
                .map(|r| r.expect("no stream error"))
                .collect()
                .await;
        assert_eq!(
            evs,
            vec![
                StreamEvent::Usage {
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 2,
                        reasoning_tokens: 5,
                        cache_read_tokens: 3,
                        cache_write_tokens: 4,
                        cache_write_5m_tokens: None,
                        cache_write_1h_tokens: None,
                    }
                },
                StreamEvent::Stop {
                    reason: "end_turn".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn prompt_errors_map_to_limits_and_transient_errors() {
        let evs = vec![
            PromptEvent::Error {
                quota: false,
                message: "-32602: unsupported model".into(),
                lock_kind: None,
                resets_at: None,
                needs_signin: false,
                refused: false,
            },
            PromptEvent::Error {
                quota: true,
                message: "quota".into(),
                lock_kind: None,
                resets_at: None,
                needs_signin: false,
                refused: false,
            },
            PromptEvent::Error {
                quota: false,
                message: "slow down".into(),
                lock_kind: Some(LockKind::Transient),
                resets_at: None,
                needs_signin: false,
                refused: false,
            },
            PromptEvent::Error {
                quota: false,
                message: "account needs sign-in".into(),
                lock_kind: None,
                resets_at: None,
                needs_signin: true,
                refused: false,
            },
            PromptEvent::Error {
                quota: false,
                message: "I can't help with that request.".into(),
                lock_kind: None,
                resets_at: None,
                needs_signin: false,
                refused: true,
            },
        ];
        let out: Vec<_> = map_prompt_events(futures::stream::iter(evs), UpdateMapper::images())
            .collect()
            .await;
        assert_eq!(
            out,
            vec![
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "-32602: unsupported model".into()
                }),
                Err(ExecError::QuotaExhausted { reset_at: None }),
                Err(ExecError::RateLimited { retry_at: None }),
                Err(ExecError::Auth("account needs sign-in".into())),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Invalid,
                    message: "I can't help with that request.".into()
                }),
            ]
        );
    }

    #[tokio::test]
    async fn turn_errors_naming_the_model_as_unknown_are_model_rejections() {
        let err = |message: &str| PromptEvent::Error {
            quota: false,
            message: message.into(),
            lock_kind: None,
            resets_at: None,
            needs_signin: false,
            refused: false,
        };
        let evs = vec![
            err("-32603: model `claude-wild-1` not found"),
            err("-32603: internal failure"),
            err("-32603: model `claude-other` not found"),
            err("-32603: Unknown model: canon-secret-model"),
        ];
        let out: Vec<_> = map_prompt_events_for(
            futures::stream::iter(evs),
            UpdateMapper::chat(),
            vec!["canon-secret-model".into(), "claude-wild-1".into()],
        )
        .collect()
        .await;
        // "model `x` not found" says nothing about the account (a rollout
        // or a client-typed name): the short rejection, never an exclusion.
        let unknown = Err(ExecError::ModelUnsupported(
            "harness does not know model `claude-wild-1`".into(),
            HarnessRejection::Rejected,
        ));
        assert_eq!(
            out,
            vec![
                unknown.clone(),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "-32603: internal failure".into()
                }),
                Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message: "-32603: model `claude-other` not found".into()
                }),
                // The canonical name counts, but only the requested one is shown.
                unknown,
            ]
        );
    }

    fn media_req(kind: MediaKind, source: MediaSource) -> CanonicalRequest {
        CanonicalRequest {
            model: "m".into(),
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    ContentPart::Text {
                        text: "look".into(),
                    },
                    ContentPart::Media {
                        kind,
                        source,
                        filename: Some("a b.pdf".into()),
                    },
                ],
            }],
            ..Default::default()
        }
    }

    fn b64(media_type: &str, data: &str) -> MediaSource {
        MediaSource::Base64 {
            media_type: media_type.into(),
            data: data.into(),
        }
    }

    /// The real prompt builder: an `audio` block needs the harness's
    /// `audio` capability, a `resource` blob its `embeddedContext`; with
    /// neither (or a URL the router did not fetch) the part is unmapped,
    /// never dropped and never a `resource_link`.
    #[test]
    fn media_prompt_blocks_follow_the_harness_caps() {
        let audio_caps = PromptCaps {
            audio: true,
            ..PromptCaps::default()
        };
        let embedded = PromptCaps {
            embedded_context: true,
            ..PromptCaps::default()
        };
        let text = json!({"type": "text", "text": "look\n"});
        let audio = media_req(MediaKind::Audio, b64("audio/wav", "UklGRg=="));
        assert_eq!(
            to_acp_prompt(&audio, audio_caps).unwrap(),
            vec![
                text.clone(),
                json!({"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="})
            ]
        );
        let pdf = media_req(MediaKind::Pdf, b64("application/pdf", "JVBERi0="));
        assert_eq!(
            to_acp_prompt(&pdf, embedded).unwrap(),
            vec![
                text,
                json!({"type": "resource", "resource": {"uri": "attachment:///a_b.pdf",
                    "mimeType": "application/pdf", "blob": "JVBERi0="}})
            ]
        );
        // No caps, the other cap, or an unfetched URL: unmapped.
        for (req, caps, kind) in [
            (&pdf, PromptCaps::default(), MediaKind::Pdf),
            (&audio, PromptCaps::default(), MediaKind::Audio),
            (&pdf, audio_caps, MediaKind::Pdf),
            (&audio, embedded, MediaKind::Audio),
            (
                &media_req(
                    MediaKind::Video,
                    MediaSource::Url {
                        url: "https://x.test/v.mp4".into(),
                    },
                ),
                embedded,
                MediaKind::Video,
            ),
        ] {
            assert_eq!(
                to_acp_prompt(req, caps),
                Err(BuildError::MediaUnmapped { kind }),
                "{kind:?} {caps:?}"
            );
        }
    }

    /// An account removed while its session is opened: the proxy moves on
    /// without a lock, and reads no account id.
    #[tokio::test]
    async fn a_removed_account_is_busy_not_failing() {
        use pill_router_core::routing::ModelPoolRouter;
        use pill_router_core::{
            ConfigStore, Database, MasterKey, RouterConfig, Vault, system_clock,
        };
        let cfg =
            RouterConfig::parse("[[accounts]]\nid = \"acct-7\"\nprovider = \"claude_code\"\n");
        let account = cfg.unwrap().accounts[0].clone();
        let dir = tempfile::tempdir().unwrap();
        // The request was planned before the account left the config.
        let config = ConfigStore::new(RouterConfig::default(), None).unwrap();
        let db = Database::open_in_memory().unwrap();
        let harness = Arc::new(pill_router_acp::HarnessManager::new(
            config.clone(),
            db.clone(),
            Arc::new(Vault::new(MasterKey::generate())),
            dir.path(),
        ));
        let pool = Arc::new(ModelPoolRouter::new(system_clock()));
        let backend = AcpBackend::new(AcpRouter::new(config, pool, db.clone(), harness));
        let ctx = ExecContext {
            private: false,
            session: None,
            sent_at: Utc::now(),
            model: "m".into(),
            requested_model: "m".into(),
            speed: None,
            speed_used: Default::default(),
        };
        let req = CanonicalRequest {
            messages: vec![user(vec![text_part("hi")])],
            ..Default::default()
        };
        match backend.execute(&account, &req, &ctx).await {
            Err(e) => assert_eq!(e, ExecError::Busy(ACCOUNT_GONE.into())),
            Ok(_) => panic!("a removed account served"),
        }
        assert!(db.recent_errors(10).unwrap().is_empty());
    }

    /// With known caps, `execute` turns an unmapped part into
    /// `MediaUnsupported` (a skip with no lock) before any harness work.
    /// Unknown caps (a cold harness) are never a skip: the harness is
    /// started first (here it cannot be: no binary), and its caps decide.
    #[tokio::test]
    async fn execute_skips_media_the_harness_cannot_take() {
        use pill_router_core::routing::ModelPoolRouter;
        use pill_router_core::{
            ConfigStore, Database, MasterKey, RouterConfig, Vault, system_clock,
        };
        // A harness that cannot start (no such binary).
        let cfg = RouterConfig::parse(
            "[harness.binaries.antigravity]\npath = \"/nonexistent/acp-harness\"\n\n\
             [[accounts]]\nid = \"ag\"\nprovider = \"antigravity\"\n",
        )
        .unwrap();
        let account = cfg.accounts[0].clone();
        let dir = tempfile::tempdir().unwrap();
        let config = ConfigStore::new(cfg, None).unwrap();
        let pool = Arc::new(ModelPoolRouter::new(system_clock()));
        let db = Database::open_in_memory().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let harness = Arc::new(pill_router_acp::HarnessManager::new(
            config.clone(),
            db.clone(),
            vault,
            dir.path(),
        ));
        let backend = AcpBackend::new(AcpRouter::new(config, pool.clone(), db, harness));
        let ctx = ExecContext {
            private: false,
            session: None,
            sent_at: Utc::now(),
            model: "m".into(),
            requested_model: "m".into(),
            speed: None,
            speed_used: Default::default(),
        };
        // A stored prompt is refused before the cold harness starts (a
        // start would fail here with another error).
        let mut template = media_req(MediaKind::Pdf, b64("application/pdf", "JVBERi0="));
        template.origin = Some(pill_router_core::ApiDialect::OpenaiResponses);
        template
            .extra
            .insert("prompt".into(), json!({"id": "pmpt_x"}));
        match backend.execute(&account, &template, &ctx).await {
            Err(ExecError::Client(m)) => assert!(m.contains("stored prompt"), "{m}"),
            Err(e) => panic!("a stored prompt reached the harness: {e:?}"),
            Ok(_) => panic!("a harness served a stored prompt"),
        }
        // A null one is no template: the PDF reaches the harness start.
        template.extra.insert("prompt".into(), Value::Null);
        match backend.execute(&account, &template, &ctx).await {
            Err(e) => assert!(
                !matches!(e, ExecError::Client(_) | ExecError::MediaUnsupported(_)),
                "{e:?}"
            ),
            Ok(_) => panic!("a harness that cannot start served a PDF"),
        }
        // Conversation state is refused the same way, never dropped (the
        // harness would answer without the earlier turns); a null one is
        // none.
        template.extra.remove("prompt");
        for (field, value) in [
            ("previous_response_id", json!("resp_x")),
            ("conversation", json!("conv_x")),
            ("conversation", json!({"id": "conv_x"})),
        ] {
            template.extra.insert(field.into(), value);
            match backend.execute(&account, &template, &ctx).await {
                Err(ExecError::Client(m)) => {
                    assert!(m.contains("conversation state"), "{field}: {m}")
                }
                Err(e) => panic!("{field} reached the harness: {e:?}"),
                Ok(_) => panic!("a harness served {field}"),
            }
            template.extra.insert(field.into(), Value::Null);
            match backend.execute(&account, &template, &ctx).await {
                Err(e) => assert!(
                    !matches!(e, ExecError::Client(_) | ExecError::MediaUnsupported(_)),
                    "null {field}: {e:?}"
                ),
                Ok(_) => panic!("a harness that cannot start served a PDF"),
            }
            template.extra.remove(field);
        }
        let pdf = media_req(MediaKind::Pdf, b64("application/pdf", "JVBERi0="));
        match backend.execute(&account, &pdf, &ctx).await {
            Err(e) => assert!(
                !matches!(e, ExecError::MediaUnsupported(_)),
                "a cold harness refused media before it started: {e:?}"
            ),
            Ok(_) => panic!("a harness that cannot start served a PDF"),
        }
        pool.prompt_caps().set(
            "ag",
            PromptCaps {
                image: true,
                audio: true,
                embedded_context: false,
            },
        );
        match backend.execute(&account, &pdf, &ctx).await {
            Err(e) => assert_eq!(e, ExecError::MediaUnsupported("pdf".into())),
            Ok(_) => panic!("a harness without embeddedContext got a PDF"),
        }
    }
}
