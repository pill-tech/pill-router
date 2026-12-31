//! Media parts on each wire: what a client part parses to (§2 of the media
//! translation spec) and what each upstream wire (and an ACP prompt) can
//! hold of a [`ContentPart::Media`] (§3).
//!
//! **The wire decides what is mapped; verification (config) decides what a
//! target accepts.** A part a wire cannot hold is never dropped: its
//! builder answers [`BuildError::MediaUnmapped`], which the engine turns
//! into a `media_unsupported` skip.
//!
//! [`ContentPart::Media`]: crate::canonical::ContentPart::Media

use base64::Engine;
use pill_router_core::modality::PromptCaps;
use pill_router_core::{ApiDialect, Modality, ModalitySet};
use serde_json::{Value, json};

use super::{BuildError, file_container_kind, file_kind, has_words, never_image, str_at};
use crate::canonical::{
    ContentPart, FileProvider, MediaKind, MediaSource, base64_data_url, normalize_media_type,
};

/// Where a media part goes: an upstream API wire or an ACP prompt (whose
/// blocks the harness's advertised capabilities allow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaWire {
    Api(ApiDialect),
    Acp(PromptCaps),
}

/// Whether a URL part of `kind` is fetched to inline bytes before it is
/// built for `wire` (the spec's "prefetch" cells): the wire takes such
/// bytes inline but not the URL.
pub fn needs_prefetch(wire: MediaWire, kind: MediaKind) -> bool {
    match wire {
        MediaWire::Api(ApiDialect::OpenaiChat) => kind != MediaKind::Video,
        MediaWire::Api(ApiDialect::OpenaiResponses) => kind == MediaKind::Audio,
        MediaWire::Api(ApiDialect::AnthropicMessages) => false,
        MediaWire::Api(ApiDialect::GeminiNative) | MediaWire::Acp(_) => true,
    }
}

/// The media kinds `dialect`'s builder maps from inline (base64) bytes:
/// what a translation to it can carry at all. A finer rule (an audio
/// format, a text file) is the builder's to apply.
pub fn base64_kinds(dialect: ApiDialect) -> ModalitySet {
    let s = ModalitySet::EMPTY.with(Modality::Pdf).with(Modality::File);
    match dialect {
        ApiDialect::OpenaiChat | ApiDialect::GeminiNative => {
            s.with(Modality::Audio).with(Modality::Video)
        }
        ApiDialect::OpenaiResponses => s.with(Modality::Audio),
        ApiDialect::AnthropicMessages => s,
    }
}

/// The capabilities a harness is taken to have while none are known (it has
/// not started yet): every block, as [`acp_kinds`] allows at plan time.
/// Only for the checks and fetches before the backend runs: the backend
/// starts the harness and builds the prompt from what it advertises.
pub const ACP_CAPS_UNKNOWN: PromptCaps = PromptCaps {
    image: true,
    audio: true,
    embedded_context: true,
};

/// The media kinds an ACP prompt can carry to a harness that advertised
/// `caps`; unknown caps (no harness initialized yet) allow every kind at
/// plan time, and the prompt-time build decides.
pub fn acp_kinds(caps: Option<PromptCaps>) -> ModalitySet {
    match caps {
        Some(c) => c.prompt_media(),
        None => ACP_CAPS_UNKNOWN.prompt_media(),
    }
}

fn unmapped(kind: MediaKind) -> BuildError {
    BuildError::MediaUnmapped { kind }
}

fn data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

/// A file name for a part that has none (some wires require one).
fn file_name(kind: MediaKind, filename: Option<&str>) -> String {
    match filename.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => f.to_string(),
        None if kind == MediaKind::Pdf => "document.pdf".into(),
        None => "file".into(),
    }
}

/// The OpenAI `input_audio` format of an audio media type: `wav` or `mp3`
/// only (what the wire takes).
fn openai_audio_format(media_type: &str) -> Option<&'static str> {
    match normalize_media_type(media_type).as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => Some("wav"),
        "audio/mpeg" | "audio/mp3" | "audio/mpeg3" | "audio/x-mpeg-3" => Some("mp3"),
        _ => None,
    }
}

/// The media type of an OpenAI `input_audio` format.
fn audio_type_of_format(format: &str) -> String {
    match format.trim().to_ascii_lowercase().as_str() {
        "mp3" | "mpeg" => "audio/mpeg".into(),
        "" => "audio/wav".into(),
        f => format!("audio/{f}"),
    }
}

/// Whether a media type says nothing about the bytes.
pub(super) fn generic_type(media_type: &str) -> bool {
    matches!(
        normalize_media_type(media_type).as_str(),
        "" | "application/octet-stream" | "binary/octet-stream" | "application/binary"
    )
}

/// A media type for inline bytes of `kind` that came with none.
fn default_type(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Pdf => "application/pdf",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------- parse

fn media(kind: Modality, source: MediaSource, filename: Option<&str>) -> ContentPart {
    ContentPart::Media {
        kind: MediaKind::of(kind),
        source,
        filename: filename.map(str::to_string),
    }
}

/// A chat `input_audio` part (`{"input_audio": {"data", "format"}}`). A
/// blank `data` is read as empty, but the scan marks it
/// [`super::MediaShape::opaque`] (passthrough only).
fn parse_input_audio(part: &Value) -> ContentPart {
    let a = part.get("input_audio").unwrap_or(&Value::Null);
    let data = str_at(a, "data").unwrap_or_default();
    let media_type = audio_type_of_format(str_at(a, "format").unwrap_or_default());
    media(
        Modality::Audio,
        MediaSource::Base64 {
            media_type,
            data: data.trim().to_string(),
        },
        None,
    )
}

/// The `audio_url` of a Responses `input_audio` part when an upstream can
/// read it, as `(media type, base64 data)`: a base64 `data:` URL of audio
/// with a payload (raw PCM included).
pub(crate) fn audio_data_url(part: &Value) -> Option<(String, &str)> {
    let (media_type, data) = base64_data_url(str_at(part, "audio_url")?)?;
    let audio = Modality::from_mime(&media_type) == Modality::Audio;
    (audio && !data.is_empty()).then_some((media_type, data))
}

/// Whether audio of (normalized) `media_type` is bare samples with no
/// header (raw PCM, G.711): its sample rate is not in the bytes.
fn headerless_audio(media_type: &str) -> bool {
    matches!(
        media_type,
        "audio/pcm"
            | "audio/x-pcm"
            | "audio/pcm16"
            | "audio/l8"
            | "audio/l16"
            | "audio/l24"
            | "audio/basic"
            | "audio/pcmu"
            | "audio/pcma"
            | "audio/mulaw"
            | "audio/alaw"
    )
}

/// The inline audio of a Responses `input_audio` part, as `(media type,
/// base64 data)`: its `audio_url` (a base64 `data:` URL, the form the
/// Responses API documents), else `input_audio: {data, format}` when the
/// part names no other source. The one rule the parser and
/// [`super::scan_media`] share: a part it gives `None` for is
/// [`super::MediaShape::opaque`] (passthrough only). That is one with
///
/// - an `audio_url` that no upstream can read ([`audio_data_url`]: a
///   remote URL, a value that is not a string);
/// - headerless audio ([`headerless_audio`]), or a `format` that is not the
///   data URL's own type: the canonical form has no place for the sample
///   rate raw PCM needs, so a translation would lose it;
/// - no `audio_url` and a `file_id` (the upstream reads the id, so a
///   `data` beside it is not what it would hear);
/// - a blank `data` and nothing else.
pub(crate) fn responses_audio(part: &Value) -> Option<(String, &str)> {
    if has_words(part.get("audio_url")) {
        let (media_type, data) = audio_data_url(part)?;
        let format = part.get("format").filter(|f| !f.is_null());
        let same_format = format.is_none_or(|f| {
            str_at(f, "type").is_some_and(|t| normalize_media_type(t) == media_type)
        });
        return (same_format && !headerless_audio(&media_type)).then_some((media_type, data));
    }
    if has_words(part.get("file_id")) {
        return None;
    }
    let a = part.get("input_audio")?;
    let data = str_at(a, "data")?.trim();
    let media_type = audio_type_of_format(str_at(a, "format").unwrap_or_default());
    (!data.is_empty()).then_some((media_type, data))
}

/// A Responses `input_audio` part, read by [`responses_audio`]. One with no
/// readable source keeps its `audio_url` as a URL (empty when it has none),
/// never empty audio; the scan marks it [`super::MediaShape::opaque`], so
/// it is never translated.
fn parse_responses_audio(part: &Value) -> ContentPart {
    let source = match responses_audio(part) {
        Some((media_type, data)) => MediaSource::Base64 {
            media_type,
            data: data.to_string(),
        },
        None => MediaSource::Url {
            url: str_at(part, "audio_url").unwrap_or_default().to_string(),
        },
    };
    media(Modality::Audio, source, None)
}

/// The inline source of a file container's `file_data` (a `data:` URL, or
/// bare base64 typed from the part's kind).
fn file_data_source(data: &str, kind: Modality) -> MediaSource {
    MediaSource::from_inline(data, default_type(MediaKind::of(kind)))
}

/// A Chat Completions media part (`input_audio`, `file`, `video_url`);
/// `None` for any other part. A `file` reads `file_data` when present,
/// else `file_id`. When the source read is blank (a `video_url` URL, an
/// `input_audio` `data`, that `file` source), it is read as empty, but the
/// scan marks it [`super::MediaShape::opaque`] (passthrough only).
pub(crate) fn parse_chat_part(part: &Value) -> Option<ContentPart> {
    match str_at(part, "type")? {
        "input_audio" => Some(parse_input_audio(part)),
        "video_url" => {
            let url = super::url_of(part.get("video_url")).unwrap_or_default();
            Some(media(Modality::Video, MediaSource::from_url(url), None))
        }
        "file" => {
            let f = part.get("file").unwrap_or(&Value::Null);
            let data = str_at(f, "file_data");
            let filename = str_at(f, "filename");
            let kind = file_container_kind(data, &[filename]);
            let source = match (data, str_at(f, "file_id")) {
                (Some(d), _) => file_data_source(d, kind),
                (None, Some(id)) => MediaSource::ProviderFile {
                    provider: FileProvider::Openai,
                    id: id.to_string(),
                },
                (None, None) => MediaSource::Url { url: String::new() },
            };
            Some(media(kind, source, filename))
        }
        _ => None,
    }
}

/// A Responses media part (`input_file`, `input_audio`); `None` for any
/// other part.
pub(crate) fn parse_responses_part(part: &Value) -> Option<ContentPart> {
    match str_at(part, "type")? {
        "input_audio" => Some(parse_responses_audio(part)),
        "input_file" => {
            let data = str_at(part, "file_data");
            let url = str_at(part, "file_url");
            let filename = str_at(part, "filename");
            let kind = file_container_kind(data, &[filename, url]);
            let source = match (data, url, str_at(part, "file_id")) {
                (Some(d), _, _) => file_data_source(d, kind),
                (None, Some(u), _) => MediaSource::from_url(u),
                (None, None, Some(id)) => MediaSource::ProviderFile {
                    provider: FileProvider::Openai,
                    id: id.to_string(),
                },
                // No source: the scan marks it `opaque` (passthrough only).
                (None, None, None) => MediaSource::Url { url: String::new() },
            };
            Some(media(kind, source, filename))
        }
        _ => None,
    }
}

/// A Responses `image_generation_call` input item with its `result` (the
/// router's own output shape, resent by a client that appends the output
/// to its input): a canonical image, `image/<output_format>` (`image/png`
/// when none is given). `None` for any other item, a null, missing or
/// empty `result` included (a stored image, by `id` with no `result`, is a
/// state item; a blanked one is passthrough only).
pub(crate) fn parse_image_generation_call(item: &Value) -> Option<ContentPart> {
    let data = super::image_generation_result(item)?.trim();
    let source = if data.starts_with("data:") {
        crate::canonical::ImageSource::from_url(data)
    } else {
        let format = str_at(item, "output_format")
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("png");
        crate::canonical::ImageSource::Base64 {
            media_type: normalize_media_type(&format!("image/{format}")),
            data: data.to_string(),
        }
    };
    Some(ContentPart::Image { source })
}

/// An Anthropic `document` block. A `content`-source document (and any
/// source type this router does not know) has no canonical form: `None`,
/// and [`super::scan_media`] marks the request `opaque` (same-dialect
/// passthrough only). A known source whose payload (`data`, `url`,
/// `file_id`) is present and not a string is read as empty here, but the
/// scan marks it [`super::MediaShape::wire_items`] (passthrough only), so
/// it is never translated. `citations` / `context` are output behaviour,
/// not input media: a translation leaves them out.
pub(crate) fn parse_anthropic_document(block: &Value) -> Option<ContentPart> {
    let src = block.get("source")?;
    let title = str_at(block, "title");
    match str_at(src, "type")? {
        "base64" => {
            let media_type = str_at(src, "media_type").unwrap_or_default();
            // An image-typed document stays a file (as the scan says).
            let kind = never_image(file_kind(Some(media_type), None, &[]));
            let media_type = if media_type.trim().is_empty() {
                default_type(MediaKind::of(kind)).to_string()
            } else {
                normalize_media_type(media_type)
            };
            Some(media(
                kind,
                MediaSource::Base64 {
                    media_type,
                    data: str_at(src, "data").unwrap_or_default().trim().to_string(),
                },
                title,
            ))
        }
        "url" => Some(media(
            Modality::Pdf,
            MediaSource::Url {
                url: str_at(src, "url").unwrap_or_default().to_string(),
            },
            title,
        )),
        "text" => {
            let text = str_at(src, "data").unwrap_or_default();
            Some(media(
                Modality::File,
                MediaSource::Base64 {
                    media_type: "text/plain".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(text.as_bytes()),
                },
                title,
            ))
        }
        "file" => Some(media(
            Modality::File,
            MediaSource::ProviderFile {
                provider: FileProvider::Anthropic,
                id: str_at(src, "file_id").unwrap_or_default().to_string(),
            },
            title,
        )),
        _ => None,
    }
}

// ---------------------------------------------------------------- build

/// A Chat Completions user content part.
pub(crate) fn chat_part(
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
) -> Result<Value, BuildError> {
    match (kind, source) {
        (MediaKind::Audio, MediaSource::Base64 { media_type, data }) => {
            let format = openai_audio_format(media_type).ok_or(unmapped(kind))?;
            Ok(json!({"type": "input_audio", "input_audio": {"data": data, "format": format}}))
        }
        (MediaKind::Video, MediaSource::Base64 { media_type, data }) => Ok(json!({
            "type": "video_url", "video_url": {"url": data_url(media_type, data)}
        })),
        (MediaKind::Video, MediaSource::Url { url }) => {
            Ok(json!({"type": "video_url", "video_url": {"url": url}}))
        }
        (MediaKind::Pdf | MediaKind::File, MediaSource::Base64 { media_type, data }) => {
            Ok(json!({"type": "file", "file": {
                "file_data": data_url(media_type, data),
                "filename": file_name(kind, filename),
            }}))
        }
        (
            _,
            MediaSource::ProviderFile {
                provider: FileProvider::Openai,
                id,
            },
        ) => {
            let mut file = json!({"file_id": id});
            if let Some(f) = filename {
                file["filename"] = json!(f);
            }
            Ok(json!({"type": "file", "file": file}))
        }
        _ => Err(unmapped(kind)),
    }
}

/// A Responses user content part. Audio goes as an `audio_url` data URL
/// (WAV and MP3 only, typed `audio/wav` or `audio/mpeg`): Codex refuses
/// chat's `input_audio: {data, format}`.
pub(crate) fn responses_part(
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
) -> Result<Value, BuildError> {
    match (kind, source) {
        (MediaKind::Audio, MediaSource::Base64 { media_type, data }) => {
            let format = openai_audio_format(media_type).ok_or(unmapped(kind))?;
            let url = data_url(&audio_type_of_format(format), data);
            Ok(json!({"type": "input_audio", "audio_url": url}))
        }
        (MediaKind::Pdf | MediaKind::File, MediaSource::Base64 { media_type, data }) => Ok(json!({
            "type": "input_file",
            "file_data": data_url(media_type, data),
            "filename": file_name(kind, filename),
        })),
        (MediaKind::Pdf | MediaKind::File, MediaSource::Url { url }) => {
            let mut v = json!({"type": "input_file", "file_url": url});
            if let Some(f) = filename {
                v["filename"] = json!(f);
            }
            Ok(v)
        }
        (
            _,
            MediaSource::ProviderFile {
                provider: FileProvider::Openai,
                id,
            },
        ) => {
            let mut v = json!({"type": "input_file", "file_id": id});
            if let Some(f) = filename {
                v["filename"] = json!(f);
            }
            Ok(v)
        }
        _ => Err(unmapped(kind)),
    }
}

/// An Anthropic `document` block.
pub(crate) fn anthropic_block(
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
) -> Result<Value, BuildError> {
    let mut block = match (kind, source) {
        (MediaKind::Pdf, MediaSource::Base64 { media_type, data })
            if normalize_media_type(media_type) == "application/pdf" =>
        {
            json!({"type": "document", "source": {
                "type": "base64", "media_type": "application/pdf", "data": data
            }})
        }
        (MediaKind::Pdf, MediaSource::Url { url }) => {
            json!({"type": "document", "source": {"type": "url", "url": url}})
        }
        (MediaKind::File, MediaSource::Base64 { media_type, data })
            if normalize_media_type(media_type) == "text/plain" =>
        {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .map_err(|_| unmapped(kind))?;
            let text = String::from_utf8(bytes).map_err(|_| unmapped(kind))?;
            json!({"type": "document", "source": {
                "type": "text", "media_type": "text/plain", "data": text
            }})
        }
        (
            _,
            MediaSource::ProviderFile {
                provider: FileProvider::Anthropic,
                id,
            },
        ) => json!({"type": "document", "source": {"type": "file", "file_id": id}}),
        _ => return Err(unmapped(kind)),
    };
    if let Some(t) = filename.filter(|t| !t.trim().is_empty()) {
        block["title"] = json!(t);
    }
    Ok(block)
}

/// A Gemini `parts` entry.
pub(crate) fn gemini_part(kind: MediaKind, source: &MediaSource) -> Result<Value, BuildError> {
    match source {
        MediaSource::Base64 { media_type, data }
            if !(kind == MediaKind::File && generic_type(media_type)) =>
        {
            Ok(json!({"inlineData": {"mimeType": media_type, "data": data}}))
        }
        _ => Err(unmapped(kind)),
    }
}

/// An ACP prompt content block (ruling W2-R1: never a `resource_link` for
/// non-image media, which a harness may ignore). `audio` needs the
/// harness's `audio` capability; a `resource` blob (PDF, video, any other
/// file) its `embeddedContext`. URL media must have been fetched first.
pub fn acp_block(
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
    caps: PromptCaps,
) -> Result<Value, BuildError> {
    let MediaSource::Base64 { media_type, data } = source else {
        return Err(unmapped(kind));
    };
    match kind {
        MediaKind::Audio if caps.audio => {
            Ok(json!({"type": "audio", "mimeType": media_type, "data": data}))
        }
        MediaKind::Pdf | MediaKind::Video | MediaKind::File if caps.embedded_context => {
            let name: String = file_name(kind, filename)
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || ".-_".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            Ok(json!({"type": "resource", "resource": {
                "uri": format!("attachment:///{name}"),
                "mimeType": media_type,
                "blob": data,
            }}))
        }
        _ => Err(unmapped(kind)),
    }
}

/// The part for an upstream API wire (the per-dialect builders call the
/// same functions).
pub fn api_part(
    dialect: ApiDialect,
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
) -> Result<Value, BuildError> {
    match dialect {
        ApiDialect::OpenaiChat => chat_part(kind, source, filename),
        ApiDialect::OpenaiResponses => responses_part(kind, source, filename),
        ApiDialect::AnthropicMessages => anthropic_block(kind, source, filename),
        ApiDialect::GeminiNative => gemini_part(kind, source),
    }
}

/// The first media part of `req` that `wire` can neither take nor get
/// fetched to inline bytes first (a URL part on a "prefetch" cell is taken
/// as mapped: the build after the fetch decides). Media in an assistant
/// turn is unmapped on every API wire but Gemini, as the builders rule.
/// For a check before any credential or fetch; the build itself is the
/// authority.
pub fn precheck(
    wire: MediaWire,
    req: &crate::canonical::CanonicalRequest,
) -> Result<(), BuildError> {
    let assistant_media = matches!(wire, MediaWire::Api(d) if d != ApiDialect::GeminiNative);
    for m in &req.messages {
        for p in &m.content {
            let ContentPart::Media {
                kind,
                source,
                filename,
            } = p
            else {
                continue;
            };
            if assistant_media && m.role == crate::canonical::Role::Assistant {
                return Err(unmapped(*kind));
            }
            if matches!(source, MediaSource::Url { .. }) && needs_prefetch(wire, *kind) {
                continue;
            }
            match wire {
                MediaWire::Api(d) => api_part(d, *kind, source, filename.as_deref()).map(|_| ())?,
                MediaWire::Acp(caps) => {
                    acp_block(*kind, source, filename.as_deref(), caps).map(|_| ())?
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::CanonicalRequest;
    use crate::dialect::{BuildError, build_request, parse_request};

    const PDF: &str = "JVBERi0xLjcK"; // "%PDF-1.7\n"
    const WAV: &str = "UklGRiQAAABXQVZF"; // "RIFF$\0\0\0WAVE"
    const MP4: &str = "AAAAGGZ0eXBpc29t"; // "\0\0\0\x18ftypisom"
    // Second payloads, so that two parts of one body never share one.
    const WAV2: &str = "UklGRiwAAABXQVZF"; // "RIFF,\0\0\0WAVE"
    const WAV3: &str = "UklGRjQAAABXQVZF"; // "RIFF4\0\0\0WAVE"
    const MP4_2: &str = "AAAAIGZ0eXBtcDQy"; // "\0\0\0\x20ftypmp42"
    const BLOB: &str = "AAECAwQF";
    const TXT: &str = "aGVsbG8gZG9j"; // "hello doc"

    fn first_media(req: &CanonicalRequest) -> (MediaKind, MediaSource, Option<String>) {
        req.messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|p| match p {
                ContentPart::Media {
                    kind,
                    source,
                    filename,
                } => Some((*kind, source.clone(), filename.clone())),
                _ => None,
            })
            .expect("a media part")
    }

    fn chat(part: Value) -> Value {
        json!({"model": "m", "messages": [{"role": "user", "content": [
            {"type": "text", "text": "q"}, part
        ]}]})
    }

    fn responses(part: Value) -> Value {
        json!({"model": "m", "input": [{"role": "user", "content": [
            {"type": "input_text", "text": "q"}, part
        ]}]})
    }

    fn anthropic(block: Value) -> Value {
        json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user", "content": [
            {"type": "text", "text": "q"}, block
        ]}]})
    }

    fn b64(media_type: &str, data: &str) -> MediaSource {
        MediaSource::Base64 {
            media_type: media_type.into(),
            data: data.into(),
        }
    }

    #[test]
    fn every_client_wire_parses_its_media_parts() {
        use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
        let id = |p: FileProvider, id: &str| MediaSource::ProviderFile {
            provider: p,
            id: id.into(),
        };
        let url = |u: &str| MediaSource::Url { url: u.into() };
        let rows: Vec<(ApiDialect, Value, MediaKind, MediaSource, Option<&str>)> = vec![
            (
                C,
                chat(json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}})),
                MediaKind::Audio,
                b64("audio/wav", WAV),
                None,
            ),
            (
                C,
                chat(json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "mp3"}})),
                MediaKind::Audio,
                b64("audio/mpeg", WAV),
                None,
            ),
            (
                C,
                chat(
                    json!({"type": "file", "file": {"file_data": format!("data:application/pdf;base64,{PDF}"), "filename": "a.pdf"}}),
                ),
                MediaKind::Pdf,
                b64("application/pdf", PDF),
                Some("a.pdf"),
            ),
            (
                C,
                chat(json!({"type": "file", "file": {"file_id": "file-1", "filename": "a.pdf"}})),
                MediaKind::Pdf,
                id(FileProvider::Openai, "file-1"),
                Some("a.pdf"),
            ),
            (
                C,
                chat(
                    json!({"type": "file", "file": {"file_data": format!("data:image/png;base64,{BLOB}")}}),
                ),
                MediaKind::File,
                b64("image/png", BLOB),
                None,
            ),
            (
                C,
                chat(
                    json!({"type": "video_url", "video_url": {"url": format!("data:video/mp4;base64,{MP4}")}}),
                ),
                MediaKind::Video,
                b64("video/mp4", MP4),
                None,
            ),
            (
                C,
                chat(json!({"type": "video_url", "video_url": {"url": "https://x.test/v.mp4"}})),
                MediaKind::Video,
                url("https://x.test/v.mp4"),
                None,
            ),
            (
                R,
                responses(
                    json!({"type": "input_file", "file_data": format!("data:application/pdf;base64,{PDF}"), "filename": "r.pdf"}),
                ),
                MediaKind::Pdf,
                b64("application/pdf", PDF),
                Some("r.pdf"),
            ),
            (
                R,
                responses(json!({"type": "input_file", "file_url": "https://x.test/r.pdf"})),
                MediaKind::Pdf,
                url("https://x.test/r.pdf"),
                None,
            ),
            (
                R,
                responses(json!({"type": "input_file", "file_id": "file-2"})),
                MediaKind::File,
                id(FileProvider::Openai, "file-2"),
                None,
            ),
            (
                R,
                responses(
                    json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}}),
                ),
                MediaKind::Audio,
                b64("audio/wav", WAV),
                None,
            ),
            (
                R,
                responses(
                    json!({"type": "input_audio", "audio_url": format!("data:audio/mpeg;base64,{WAV}")}),
                ),
                MediaKind::Audio,
                b64("audio/mpeg", WAV),
                None,
            ),
            (
                A,
                anthropic(
                    json!({"type": "document", "title": "t.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": PDF}}),
                ),
                MediaKind::Pdf,
                b64("application/pdf", PDF),
                Some("t.pdf"),
            ),
            (
                A,
                anthropic(
                    json!({"type": "document", "source": {"type": "base64", "media_type": "audio/wav", "data": WAV}}),
                ),
                MediaKind::Audio,
                b64("audio/wav", WAV),
                None,
            ),
            (
                A,
                anthropic(
                    json!({"type": "document", "source": {"type": "url", "url": "https://x.test/a"}}),
                ),
                MediaKind::Pdf,
                url("https://x.test/a"),
                None,
            ),
            (
                A,
                anthropic(
                    json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "hello doc"}}),
                ),
                MediaKind::File,
                b64("text/plain", TXT),
                None,
            ),
            (
                A,
                anthropic(
                    json!({"type": "document", "source": {"type": "file", "file_id": "file_3"}}),
                ),
                MediaKind::File,
                id(FileProvider::Anthropic, "file_3"),
                None,
            ),
        ];
        for (wire, body, kind, source, filename) in rows {
            let req = parse_request(wire, &body).unwrap();
            assert_eq!(
                first_media(&req),
                (kind, source, filename.map(str::to_string)),
                "{wire:?} {body}"
            );
            // The parse never loses the text beside it.
            assert!(req.prompt_text().contains('q'));
        }
        // A `content` document has no canonical form (the scan marks it
        // opaque: passthrough only).
        let body =
            anthropic(json!({"type": "document", "source": {"type": "content", "content": []}}));
        let req = parse_request(A, &body).unwrap();
        assert!(
            req.messages[0]
                .content
                .iter()
                .all(|p| !matches!(p, ContentPart::Media { .. }))
        );
        assert!(crate::dialect::scan_media(A, &body).opaque);
    }

    /// The scan's `nested` / `file_ids` / `opaque` flags, per client wire:
    /// media the parsers flatten to text (tool results, system and
    /// developer content) are nested; file ids are noted by provider; an
    /// image by file id is opaque.
    #[test]
    fn scan_flags_per_wire() {
        use crate::canonical::FileProviderSet;
        use crate::dialect::{MediaShape, scan_media};
        use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
        let du = format!("data:application/pdf;base64,{PDF}");
        let chat_file = json!({"type": "file", "file": {"file_data": du, "filename": "a.pdf"}});
        let resp_file = json!({"type": "input_file", "file_data": du, "filename": "a.pdf"});
        let doc = json!({"type": "document",
            "source": {"type": "base64", "media_type": "application/pdf", "data": PDF}});
        let pdf = ModalitySet::of(&[Modality::Pdf]);
        let nested = MediaShape {
            kinds: pdf,
            nested: pdf,
            inline_bytes: 9,
            ..MediaShape::default()
        };
        let top = MediaShape {
            kinds: pdf,
            inline_bytes: 9,
            ..MediaShape::default()
        };
        let rows: Vec<(ApiDialect, Value, MediaShape)> = vec![
            // Chat: `tool`, `system` and `developer` messages are nested; a
            // user message is not.
            (
                C,
                json!({"model": "m", "messages": [
                {"role": "assistant", "content": null,
                 "tool_calls": [{"id": "t1", "type": "function",
                                 "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "t1", "content": [chat_file]}]}),
                nested,
            ),
            (
                C,
                json!({"model": "m", "messages": [
                {"role": "system", "content": [chat_file]},
                {"role": "user", "content": "q"}]}),
                nested,
            ),
            (
                C,
                json!({"model": "m", "messages": [
                {"role": "developer", "content": [chat_file]},
                {"role": "user", "content": "q"}]}),
                nested,
            ),
            (C, chat(chat_file.clone()), top),
            // Responses: a `function_call_output`'s output and a `system` /
            // `developer` message (typed or not) are nested.
            (
                R,
                json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "t1", "output": [resp_file]}]}),
                nested,
            ),
            (
                R,
                json!({"model": "m", "input": [
                {"role": "system", "content": [resp_file]},
                {"role": "user", "content": "q"}]}),
                nested,
            ),
            (
                R,
                json!({"model": "m", "input": [
                {"type": "message", "role": "developer", "content": [resp_file]},
                {"role": "user", "content": "q"}]}),
                nested,
            ),
            (R, responses(resp_file.clone()), top),
            // Anthropic: a `tool_result` and the top-level `system` are nested.
            (
                A,
                json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [doc]}]}]}),
                nested,
            ),
            (
                A,
                json!({"model": "m", "max_tokens": 10, "system": [doc],
                "messages": [{"role": "user", "content": "q"}]}),
                nested,
            ),
            (A, anthropic(doc.clone()), top),
        ];
        for (wire, body, want) in rows {
            let got = scan_media(wire, &body);
            assert_eq!(got, want, "{wire:?} {body}");
            assert_eq!(got.passthrough_only(), want != top, "{wire:?} {body}");
        }

        // File ids: noted by provider, never opaque for a file container.
        let openai = FileProviderSet::default().with(FileProvider::Openai);
        for (wire, body) in [
            (
                C,
                chat(json!({"type": "file", "file": {"file_id": "file-x", "filename": "a.pdf"}})),
            ),
            (
                R,
                responses(json!({"type": "input_file", "file_id": "file-x", "filename": "a.pdf"})),
            ),
        ] {
            let got = scan_media(wire, &body);
            assert_eq!(got.file_ids, openai, "{wire:?}");
            assert_eq!(got.kinds, pdf, "{wire:?}");
            assert!(!got.opaque && !got.passthrough_only(), "{wire:?}");
            assert!(!got.is_empty(), "{wire:?}");
        }
        // A Responses image by file id: opaque, and pinned to its provider.
        let got = scan_media(
            R,
            &responses(json!({"type": "input_image", "file_id": "file-i"})),
        );
        assert!(got.opaque && got.passthrough_only());
        assert_eq!(got.file_ids, openai);
        assert_eq!(got.kinds, ModalitySet::of(&[Modality::Image]));
        // Anthropic `document` by file id: pinned, not opaque.
        let got = scan_media(
            A,
            &anthropic(json!({"type": "document", "source": {"type": "file", "file_id": "f"}})),
        );
        let anthropic_ids = FileProviderSet::default().with(FileProvider::Anthropic);
        assert_eq!(got.file_ids, anthropic_ids);
        assert!(!got.opaque);
        // An Anthropic image by file id: opaque, and pinned to its provider,
        // at the top level and inside a tool result alike.
        let image = json!({"type": "image", "source": {"type": "file", "file_id": "file_i"}});
        let image_kinds = ModalitySet::of(&[Modality::Image]);
        for body in [
            anthropic(image.clone()),
            json!({"model": "m", "max_tokens": 10, "messages": [{"role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [image]}]}]}),
        ] {
            let got = scan_media(A, &body);
            assert!(got.opaque && got.passthrough_only(), "{body}");
            assert_eq!(got.file_ids, anthropic_ids, "{body}");
            assert_eq!(got.kinds, image_kinds, "{body}");
            assert_eq!(got.inline_bytes, 0, "{body}");
            assert!(!got.is_empty(), "{body}");
        }
        // The same image inline is neither.
        let got = scan_media(
            A,
            &anthropic(json!({"type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": BLOB}})),
        );
        assert!(!got.opaque && !got.passthrough_only());
        assert!(got.file_ids.is_empty());
        assert_eq!(got.kinds, image_kinds);

        // A Responses stored prompt: the shape is a template, and its
        // `input_file` / `input_image` variable values are nested (an image
        // by file id stays opaque and pinned).
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x", "variables": {
                "doc": resp_file,
                "pic": {"type": "input_image", "file_id": "file-i"},
                "who": "reader",
            }}}),
        );
        let both = ModalitySet::of(&[Modality::Pdf, Modality::Image]);
        assert_eq!(
            got,
            MediaShape {
                kinds: both,
                nested: both,
                opaque: true,
                file_ids: openai,
                inline_bytes: 9,
                file_excess: 0,
                template: true,
                state: false,
                state_items: false,
                reasoning_ids: false,
                wire_items: false,
                system_images: false,
                wire_tools: false,
                chat_tools: false,
                muse: false,
            }
        );
        assert!(got.passthrough_only() && !got.is_empty());
        // A stored prompt with no media still counts.
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x"}}),
        );
        assert!(got.template && !got.is_empty() && !got.passthrough_only());
        assert!(got.kinds.media().is_empty());
        // Text-only variables (strings, arrays of them, plain objects) are
        // no media: not opaque.
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x", "variables": {
                "who": "reader", "tags": ["a", "b"], "meta": {"k": "v"},
            }}}),
        );
        assert!(got.template && !got.opaque && !got.passthrough_only());
        // An image by URL in a variable has no canonical form either:
        // opaque, so passthrough only (never a build, which would lose it).
        let image = ModalitySet::of(&[Modality::Image]);
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x", "variables": {
                "pic": {"type": "input_image", "image_url": "https://example.com/a.png"},
            }}}),
        );
        assert_eq!(
            got,
            MediaShape {
                kinds: image,
                nested: image,
                opaque: true,
                template: true,
                ..MediaShape::default()
            }
        );
        assert!(got.passthrough_only());
        // An array value is walked one level: its parts count (kinds,
        // inline bytes, file ids) like single values.
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x", "variables": {
                "docs": [resp_file, {"type": "input_file", "file_id": "file-a"}, "note"],
            }}}),
        );
        assert!(got.template && got.opaque && got.passthrough_only());
        assert_eq!(got.file_ids, openai);
        assert_eq!(got.inline_bytes, 9);
        assert!(got.kinds.contains(Modality::Pdf) && got.nested.contains(Modality::Pdf));
        // A `prompt` or `variables` that is not an object: contents
        // unknown, so opaque; a null `variables` is none.
        for prompt in [
            json!("pmpt_x"),
            json!(["pmpt_x"]),
            json!({"id": "pmpt_x", "variables": "doc"}),
            json!({"id": "pmpt_x", "variables": [resp_file]}),
        ] {
            let got = scan_media(R, &json!({"model": "m", "input": "q", "prompt": prompt}));
            assert!(
                got.template && got.opaque && got.passthrough_only(),
                "{prompt}"
            );
        }
        let got = scan_media(
            R,
            &json!({"model": "m", "input": "q", "prompt": {"id": "pmpt_x", "variables": null}}),
        );
        assert!(got.template && !got.opaque, "null variables");
        // A null `prompt` is no template at all.
        let got = scan_media(R, &json!({"model": "m", "input": "q", "prompt": null}));
        assert!(!got.template && got.is_empty());
        // `prompt` means nothing on another client wire.
        let chat_prompt = json!({"model": "m", "messages": [], "prompt": {"id": "pmpt_x"}});
        assert!(!scan_media(C, &chat_prompt).template);
    }

    #[test]
    fn responses_conversation_state_is_scanned() {
        use crate::dialect::scan_media;
        use ApiDialect::{OpenaiChat as C, OpenaiResponses as R};
        for (field, value) in [
            ("previous_response_id", json!("resp_x")),
            ("conversation", json!("conv_x")),
            ("conversation", json!({"id": "conv_x"})),
        ] {
            let mut body = json!({"model": "m", "input": "q"});
            body[field] = value;
            let got = scan_media(R, &body);
            assert!(got.state && !got.template && !got.is_empty(), "{body}");
            assert!(got.responses_only() && !got.passthrough_only(), "{body}");
            assert!(got.kinds.media().is_empty(), "{body}");
            // A null one refers to nothing.
            body[field] = Value::Null;
            let got = scan_media(R, &body);
            assert!(!got.state && got.is_empty(), "{body}");
            // The fields mean nothing on another client wire.
            let mut chat = json!({"model": "m", "messages": []});
            chat[field] = json!("resp_x");
            assert!(!scan_media(C, &chat).state, "{chat}");
        }
        // With a stored prompt and media, every mark is kept.
        let got = scan_media(
            R,
            &json!({"model": "m", "previous_response_id": "resp_x",
                "prompt": {"id": "pmpt_x"},
                "input": [{"role": "user", "content": [
                    {"type": "input_file", "file_data": format!("data:application/pdf;base64,{PDF}"),
                     "filename": "a.pdf"}]}]}),
        );
        assert!(got.state && got.template, "{got:?}");
        assert!(got.kinds.contains(Modality::Pdf), "{got:?}");
    }

    /// Responses input items with no canonical form (a default-deny
    /// allow-list: every type the parser does not map, a future one
    /// included) mark [`MediaShape::wire_items`]: passthrough only, but
    /// neither conversation state nor Responses-only (a passthrough Codex
    /// HTTP OAuth account takes them). The parser drops each of them but
    /// an item whose `type` is not a string, which it keeps as a `message`.
    #[test]
    fn responses_uncanonical_items_are_passthrough_only() {
        use crate::dialect::scan_media;
        use ApiDialect::{OpenaiChat as C, OpenaiResponses as R};
        let user = json!({"role": "user", "content": [{"type": "input_text", "text": "q"}]});
        for item in [
            json!({"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch",
                   "input": "*** Begin Patch"}),
            json!({"type": "custom_tool_call_output", "call_id": "c1", "output": "done"}),
            json!({"type": "local_shell_call", "call_id": "c2", "status": "completed",
                   "action": {"type": "exec", "command": ["ls"]}}),
            json!({"type": "local_shell_call_output", "call_id": "c2", "output": "a.txt"}),
            json!({"type": "web_search_call", "id": "ws_1", "status": "completed",
                   "action": {"type": "search", "query": "rust"}}),
            json!({"type": "file_search_call", "id": "fs_1", "queries": ["x"],
                   "status": "completed"}),
            json!({"type": "computer_call", "call_id": "c3", "action": {"type": "click"}}),
            json!({"type": "computer_call_output", "call_id": "c3",
                   "output": {"type": "computer_screenshot", "image_url": "https://x/a.png"}}),
            json!({"type": "code_interpreter_call", "id": "ci_1", "code": "1+1"}),
            json!({"type": "shell_call", "call_id": "c4", "action": {"commands": ["ls"]}}),
            json!({"type": "shell_call_output", "call_id": "c4", "output": []}),
            json!({"type": "apply_patch_call", "call_id": "c5", "operation": {}}),
            json!({"type": "apply_patch_call_output", "call_id": "c5", "output": "ok"}),
            json!({"type": "mcp_call", "id": "mcp_1", "server_label": "s", "name": "t",
                   "arguments": "{}"}),
            json!({"type": "mcp_list_tools", "id": "mcpl_1", "server_label": "s", "tools": []}),
            json!({"type": "mcp_approval_request", "id": "mcpr_1", "server_label": "s",
                   "name": "t", "arguments": "{}"}),
            json!({"type": "mcp_approval_response", "approval_request_id": "mcpr_1",
                   "approve": true}),
            // The `/responses/compact` item, as the API and Codex name it
            // (Codex reads `compaction_summary` as an alias), and Codex's
            // context compaction.
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "gAAAcmp"}),
            json!({"type": "compaction_summary", "encrypted_content": "gAAAcmp"}),
            json!({"type": "context_compaction", "encrypted_content": "gAAAcmp"}),
            // An image generation call with neither its image nor an `id`,
            // and one whose image a client blanked (Codex CLI keeps the
            // `id`): not state, since the `result` is there.
            json!({"type": "image_generation_call", "status": "completed"}),
            json!({"type": "image_generation_call", "id": "ig_1", "status": "completed",
                   "result": ""}),
            json!({"type": "image_generation_call", "id": "ig_1", "result": "  "}),
            json!({"type": "image_generation_call", "id": "ig_1", "result": 7}),
            // Any future type.
            json!({"type": "future_item", "data": 1}),
        ] {
            let body = json!({"model": "m", "input": [item, user]});
            let got = scan_media(R, &body);
            assert!(got.wire_items && got.passthrough_only(), "{body}");
            assert!(
                !got.state && !got.state_items && !got.responses_only(),
                "{body}"
            );
            assert!(
                !got.reasoning_ids && !got.opaque && !got.is_empty(),
                "{body}"
            );
            assert!(got.kinds.media().is_empty(), "{body}");
            // Why: the parse drops it, so every build would.
            let req = parse_request(R, &body).unwrap();
            assert_eq!(req.messages.len(), 1, "{body}");
            assert_eq!(req.messages[0].content.len(), 1, "{body}");
            // It means nothing on another client wire.
            let chat = json!({"model": "m", "messages": [item]});
            assert!(!scan_media(C, &chat).wire_items, "{chat}");
        }
        // A `type` that is not a string: marked by default-deny. The parse
        // keeps it as a `message` (here merged into the user turn), so the
        // mark pins it to passthrough rather than guarding a drop.
        let item = json!({"type": 7, "role": "user", "content": "q"});
        let body = json!({"model": "m", "input": [item, user]});
        let got = scan_media(R, &body);
        assert!(got.wire_items && got.passthrough_only(), "{body}");
        assert!(!got.state && !got.responses_only(), "{body}");
        let req = parse_request(R, &body).unwrap();
        assert_eq!(req.messages.len(), 1, "{body}");
        assert_eq!(req.messages[0].content.len(), 2, "{body}");
        // The types with a canonical form, and the bare content parts
        // (their handling is unchanged), mark nothing.
        for item in [
            json!({"type": "message", "role": "user", "content": "q"}),
            json!({"role": "user", "content": "q"}),
            json!({"type": null, "role": "user", "content": "q"}),
            json!({"type": "reasoning", "summary": [], "encrypted_content": "gAAA"}),
            json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "c", "output": "ok"}),
            json!({"type": "image_generation_call", "id": "ig_1", "result": "iVBORw0KGgo="}),
            json!({"type": "input_text", "text": "q"}),
            json!({"type": "input_image", "image_url": "https://x/a.png"}),
            json!(null),
        ] {
            let body = json!({"model": "m", "input": [item, user]});
            assert!(!scan_media(R, &body).wire_items, "{body}");
        }
        // With conversation state too: both marks, each its own.
        let body = json!({"model": "m", "previous_response_id": "resp_x", "input": [
            {"type": "item_reference", "id": "msg_x"},
            {"type": "custom_tool_call", "call_id": "c1", "name": "f", "input": "x"}, user]});
        let got = scan_media(R, &body);
        assert!(got.wire_items && got.state && got.state_items, "{got:?}");
    }

    /// An `input_image` in a Responses `system` / `developer` message
    /// marks [`MediaShape::system_images`]: passthrough only, since the
    /// parser keeps only the system text. It still counts as image media
    /// (kinds, inline bytes, the file-id pin). Images elsewhere, a tool
    /// output's included, keep their handling; a nested system file stays
    /// passthrough only by its kind.
    #[test]
    fn responses_system_images_are_passthrough_only() {
        use crate::canonical::FileProviderSet;
        use crate::dialect::scan_media;
        use ApiDialect::OpenaiResponses as R;
        let image = ModalitySet::of(&[Modality::Image]);
        let openai = FileProviderSet::default().with(FileProvider::Openai);
        let user = json!({"role": "user", "content": "q"});
        let url = json!({"type": "input_image", "image_url": "https://x/a.png"});
        let inline = json!({"type": "input_image",
            "image_url": format!("data:image/png;base64,{BLOB}")});
        let by_id = json!({"type": "input_image", "file_id": "file-i"});
        for role in ["system", "developer"] {
            for typed in [false, true] {
                for (part, bytes, ids) in [
                    (&url, 0, FileProviderSet::default()),
                    (&inline, 6, FileProviderSet::default()),
                    (&by_id, 0, openai),
                ] {
                    let mut msg = json!({"role": role, "content": [
                        {"type": "input_text", "text": "be brief"}, part]});
                    if typed {
                        msg["type"] = json!("message");
                    }
                    let body = json!({"model": "m", "input": [msg, user]});
                    let got = scan_media(R, &body);
                    assert!(got.passthrough_only() && !got.state_items, "{body}");
                    assert!(!got.wire_items && !got.is_empty(), "{body}");
                    assert_eq!(got.kinds, image, "{body}");
                    assert_eq!(got.nested, image, "{body}");
                    assert_eq!(got.inline_bytes, bytes, "{body}");
                    assert_eq!(got.file_ids, ids, "{body}");
                    // Why: the parse keeps only the system text.
                    let req = parse_request(R, &body).unwrap();
                    assert_eq!(req.system.as_deref(), Some("be brief"), "{body}");
                    assert!(
                        req.messages
                            .iter()
                            .flat_map(|m| &m.content)
                            .all(|p| !matches!(
                                p,
                                ContentPart::Image { .. } | ContentPart::Media { .. }
                            )),
                        "{body}"
                    );
                }
            }
        }
        // A user image and a tool output's image (lifted to a user image)
        // keep their handling: not marked, not passthrough only. A chat
        // system image is marked now: see
        // `chat_and_anthropic_system_images_are_passthrough_only`.
        for (wire, body) in [
            (R, responses(url.clone())),
            (
                R,
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "t1", "output": [url]}]}),
            ),
        ] {
            let got = scan_media(wire, &body);
            assert!(!got.passthrough_only(), "{body}");
            assert_eq!(got.kinds, image, "{body}");
        }
        // A nested system file: passthrough only by its kind, as before.
        let file = json!({"type": "input_file",
            "file_data": format!("data:application/pdf;base64,{PDF}"), "filename": "a.pdf"});
        for role in ["system", "developer"] {
            let body = json!({"model": "m", "input": [
                {"role": role, "content": [file]}, user]});
            let got = scan_media(R, &body);
            assert!(got.passthrough_only(), "{body}");
            assert_eq!(got.nested, ModalitySet::of(&[Modality::Pdf]), "{body}");
        }
    }

    /// Parts of a `function_call_output`'s `output` array with no canonical
    /// form (the message content allow-list, `refusal` aside) mark
    /// [`MediaShape::wire_items`]: the tool result keeps only their text.
    /// Allowed parts, a type-less part, a bare string and a string or null
    /// `output` are not marked.
    #[test]
    fn responses_unknown_tool_output_parts_are_passthrough_only() {
        use crate::dialect::scan_media;
        use ApiDialect::OpenaiResponses as R;
        let turn = |output: Value| {
            json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "t1", "output": output}]})
        };
        for output in [
            json!([{"type": "input_text", "text": "a"}, {"type": "some_future_part"}]),
            json!([{"type": "output_audio", "data": "AAAA"}]),
            json!([{"type": 7, "text": "a"}]),
            // A refusal's words are not in `text`: the tool result would
            // lose them.
            json!([{"type": "refusal", "refusal": "I can't"}]),
            json!([{"type": "input_text", "text": "a"}, {"type": "refusal", "refusal": "d"}]),
        ] {
            let body = turn(output);
            let got = scan_media(R, &body);
            assert!(got.wire_items && got.passthrough_only(), "{body}");
            assert!(!got.state && !got.responses_only(), "{body}");
            assert!(got.kinds.media().is_empty() && !got.is_empty(), "{body}");
        }
        for output in [
            json!([
                {"type": "input_text", "text": "a"},
                {"type": "output_text", "text": "b"},
                {"type": "text", "text": "c"},
                {"type": "input_image", "image_url": "https://x/a.png"},
                {"type": "input_file", "file_url": "https://x/a.pdf"},
                {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}},
            ]),
            json!([{"text": "a"}, {"type": null, "text": "b"}]),
            json!(["a", "b"]),
            json!("ok"),
            json!(null),
        ] {
            let body = turn(output);
            assert!(!scan_media(R, &body).wire_items, "{body}");
        }
    }

    /// A `refusal` part in a `function_call_output`'s `output` marks
    /// [`MediaShape::wire_items`]: the tool result keeps only the `text` of
    /// its parts, so a translation would drop the refusal's words.
    #[test]
    fn a_tool_output_refusal_is_passthrough_only() {
        use crate::dialect::scan_media;
        use ApiDialect::OpenaiResponses as R;
        let body = json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "t1",
             "output": [{"type": "refusal", "refusal": "I can't"}]}]});
        let got = scan_media(R, &body);
        assert!(got.wire_items && got.passthrough_only(), "{got:?}");
        // Why: the parse keeps none of its words.
        let req = parse_request(R, &body).unwrap();
        let result = req
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .expect("a tool result");
        assert!(!result.contains("I can't"), "{result}");
    }

    /// Responses tool definitions with no canonical form (a default-deny
    /// allow-list: only a `function` tool with a string `name` has one)
    /// and a `tool_choice` with none (only `auto`, `none`, `required`,
    /// null and a named function choice have one) mark
    /// [`MediaShape::wire_tools`]: neither passthrough only nor state, but
    /// media all the same. The parser keeps function tools only, so a
    /// translation would serve the request with none of them.
    #[test]
    fn responses_uncanonical_tools_are_marked() {
        use crate::dialect::{
            MediaShape, is_uncanonical_tool, is_uncanonical_tool_choice, scan_media,
        };
        use ApiDialect::{OpenaiChat as C, OpenaiResponses as R};
        let marked = |got: &MediaShape, at: &Value| {
            assert!(got.wire_tools, "{at}");
            assert!(!got.passthrough_only() && !got.state, "{at}");
            assert!(!got.responses_only() && !got.is_empty(), "{at}");
            assert!(!got.wire_items && got.kinds.media().is_empty(), "{at}");
        };
        let func = json!({"type": "function", "name": "f", "parameters": {"type": "object"}});
        for tool in [
            json!({"type": "custom", "name": "exec", "description": "Run a shell command."}),
            json!({"type": "custom", "name": "apply_patch",
                   "format": {"type": "grammar", "syntax": "lark", "definition": "x"}}),
            json!({"type": "web_search"}),
            json!({"type": "web_search_preview"}),
            json!({"type": "web_search_preview_2025_03_11"}),
            json!({"type": "local_shell"}),
            json!({"type": "shell"}),
            json!({"type": "apply_patch"}),
            json!({"type": "mcp", "server_label": "s", "server_url": "https://x/mcp"}),
            json!({"type": "image_generation"}),
            json!({"type": "file_search", "vector_store_ids": ["vs_1"]}),
            json!({"type": "code_interpreter", "container": {"type": "auto"}}),
            json!({"type": "computer_use_preview", "display_width": 1024,
                   "display_height": 768, "environment": "browser"}),
            // Codex's MCP tools and Muse Code's.
            json!({"type": "namespace", "name": "mcp__x", "tools": [func]}),
            json!({"type": "namespace", "name": "muse", "tools": [func]}),
            // Any future type, a non-string or missing `type`, an entry
            // that is not an object, a function with no string name.
            json!({"type": "future_tool"}),
            json!({"type": 7, "name": "f"}),
            json!({"name": "f"}),
            json!(7),
            json!("function"),
            json!({"type": "function"}),
            json!({"type": "function", "name": 7}),
        ] {
            assert!(is_uncanonical_tool(&tool), "{tool}");
            let body = json!({"model": "m", "input": "q", "tools": [func, tool]});
            marked(&scan_media(R, &body), &body);
            // A chat body with the same keys is marked too: none of them
            // is a chat function tool (no `function` with a string
            // `name`).
            let chat = json!({"model": "m", "messages": [], "tools": [tool]});
            assert!(scan_media(C, &chat).wire_tools, "{chat}");
        }
        // Function tools only, with each canonical choice: no mark.
        assert!(!is_uncanonical_tool(&func));
        for choice in [
            None,
            Some(json!("auto")),
            Some(json!("none")),
            Some(json!("required")),
            Some(json!(null)),
            Some(json!({"type": "function", "name": "f"})),
            // The chat shape the parser reads too.
            Some(json!({"type": "function", "function": {"name": "f"}})),
        ] {
            let mut body = json!({"model": "m", "input": "q", "tools": [func]});
            if let Some(c) = &choice {
                assert!(!is_uncanonical_tool_choice(c), "{c}");
                body["tool_choice"] = c.clone();
            }
            let got = scan_media(R, &body);
            assert!(!got.wire_tools && got.is_empty(), "{body}");
        }
        assert!(!scan_media(R, &json!({"model": "m", "input": "q", "tools": []})).wire_tools);
        assert!(!scan_media(R, &json!({"model": "m", "input": "q", "tools": null})).wire_tools);
        // A `tools` that is neither an array nor null: marked by
        // default-deny (the parse reads nothing of it).
        for tools in [
            json!({"type": "custom", "name": "exec"}),
            json!("exec"),
            json!(7),
        ] {
            let body = json!({"model": "m", "input": "q", "tools": tools});
            marked(&scan_media(R, &body), &body);
            assert!(parse_request(R, &body).unwrap().tools.is_empty(), "{body}");
        }
        // A choice with no canonical form, whatever the tools.
        for choice in [
            json!({"type": "allowed_tools", "mode": "auto",
                   "tools": [{"type": "function", "name": "f"}]}),
            json!({"type": "custom", "name": "exec"}),
            json!({"type": "web_search"}),
            json!({"type": "mcp", "server_label": "s"}),
            json!({"type": "function"}),
            json!({"type": "function", "function": {}}),
            json!({"type": "function", "function": {"name": 7}}),
            json!("x"),
            json!(7),
        ] {
            assert!(is_uncanonical_tool_choice(&choice), "{choice}");
            let body = json!({"model": "m", "input": "q", "tools": [func], "tool_choice": choice});
            marked(&scan_media(R, &body), &body);
            // None of them is a canonical chat choice either.
            let chat = json!({"model": "m", "messages": [], "tool_choice": choice});
            assert!(scan_media(C, &chat).wire_tools, "{chat}");
        }
        // Codex CLI's request shape: `custom` tools.
        let codex = json!({"model": "m", "stream": true, "instructions": "You are a coding agent.",
            "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "list the files"}]}],
            "tools": [
                {"type": "custom", "name": "exec", "description": "Run a shell command."},
                {"type": "custom", "name": "apply_patch", "description": "Apply a patch."}
            ],
            "tool_choice": "auto", "parallel_tool_calls": false});
        marked(&scan_media(R, &codex), &codex);
        // Why: the parse keeps none of them.
        assert!(parse_request(R, &codex).unwrap().tools.is_empty());
    }

    /// An `image_generation_call` with its `result` (the router's output,
    /// resent): a user image, `image/<output_format>` (`png` by default).
    /// A tool result after it in the same user turn goes first, and an
    /// image between parallel tool calls never splits their turn. A null
    /// or missing `result` with an `id` stays a state item; an empty one is
    /// passthrough only. Neither is ever an image.
    #[test]
    fn image_generation_call_results_parse_to_user_images() {
        use crate::canonical::ImageSource;
        use crate::dialect::{is_state_item, scan_media};
        let r = ApiDialect::OpenaiResponses;
        for (format, want) in [
            (None, "image/png"),
            (Some("jpeg"), "image/jpeg"),
            (Some("webp"), "image/webp"),
            (Some(""), "image/png"),
        ] {
            let mut item = json!({"type": "image_generation_call", "id": "ig_1",
                "status": "completed", "result": "iVBORw0KGgo="});
            if let Some(f) = format {
                item["output_format"] = json!(f);
            }
            let body = json!({"model": "m", "input": [
                {"role": "user", "content": "draw"}, item,
                {"role": "user", "content": "bluer"}]});
            let req = parse_request(r, &body).unwrap();
            assert_eq!(req.messages.len(), 1, "{body}");
            assert_eq!(req.messages[0].role, crate::canonical::Role::User);
            assert_eq!(
                req.messages[0].content[1],
                ContentPart::Image {
                    source: ImageSource::Base64 {
                        media_type: want.into(),
                        data: "iVBORw0KGgo=".into()
                    }
                },
                "{body}"
            );
        }
        // After a tool call: its result leads the user turn, the image
        // follows, and the Anthropic build sends `tool_result` first.
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "go"},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "image_generation_call", "id": "ig_1", "result": "iVBORw0KGgo="},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"role": "user", "content": "next"}]});
        let req = parse_request(r, &body).unwrap();
        let last = req.messages.last().unwrap();
        assert!(
            matches!(last.content[0], ContentPart::ToolResult { .. }),
            "{last:?}"
        );
        assert!(
            matches!(last.content[1], ContentPart::Image { .. }),
            "{last:?}"
        );
        assert!(
            matches!(last.content[2], ContentPart::Text { .. }),
            "{last:?}"
        );
        let built = build_request(ApiDialect::AnthropicMessages, &req, "m").unwrap();
        let blocks = built["messages"].as_array().unwrap().last().unwrap()["content"].clone();
        assert_eq!(blocks[0]["type"], "tool_result", "{built}");
        assert_eq!(blocks[1]["type"], "image", "{built}");
        assert_eq!(blocks[1]["source"]["data"], "iVBORw0KGgo=", "{built}");
        // An image between two parallel tool calls of one turn: the calls
        // stay one assistant turn, their results lead the next user turn,
        // and the image follows them.
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "go"},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
            {"type": "image_generation_call", "id": "ig_1", "result": "iVBORw0KGgo="},
            {"type": "function_call", "call_id": "c2", "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"type": "function_call_output", "call_id": "c2", "output": "ok"}]});
        let req = parse_request(r, &body).unwrap();
        assert_eq!(req.messages.len(), 3, "{:?}", req.messages);
        let (asst, user) = (&req.messages[1], &req.messages[2]);
        assert_eq!(asst.role, crate::canonical::Role::Assistant);
        let ids: Vec<_> = asst
            .content
            .iter()
            .map(|p| match p {
                ContentPart::ToolUse { id, .. } => id.as_str(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ids, ["c1", "c2"], "{asst:?}");
        assert_eq!(user.role, crate::canonical::Role::User);
        assert_eq!(user.content.len(), 3, "{user:?}");
        for (i, want) in ["c1", "c2"].into_iter().enumerate() {
            assert!(
                matches!(&user.content[i], ContentPart::ToolResult { tool_use_id, .. }
                    if tool_use_id == want),
                "{user:?}"
            );
        }
        assert!(
            matches!(user.content[2], ContentPart::Image { .. }),
            "{user:?}"
        );
        let built = build_request(ApiDialect::AnthropicMessages, &req, "m").unwrap();
        let msgs = built["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{built}");
        assert_eq!(msgs[1]["role"], "assistant", "{built}");
        let uses = msgs[1]["content"].as_array().unwrap();
        assert_eq!(uses.len(), 2, "{built}");
        assert!(uses.iter().all(|b| b["type"] == "tool_use"), "{built}");
        let blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3, "{built}");
        assert_eq!(blocks[0]["type"], "tool_result", "{built}");
        assert_eq!(blocks[0]["tool_use_id"], "c1", "{built}");
        assert_eq!(blocks[1]["type"], "tool_result", "{built}");
        assert_eq!(blocks[1]["tool_use_id"], "c2", "{built}");
        assert_eq!(blocks[2]["type"], "image", "{built}");
        // A null or missing `result` with an `id`: a state item, no image,
        // no media kind.
        for item in [
            json!({"type": "image_generation_call", "id": "ig_1", "result": null}),
            json!({"type": "image_generation_call", "id": "ig_1"}),
        ] {
            assert!(is_state_item(&item), "{item}");
            let body = json!({"model": "m", "input": [item, {"role": "user", "content": "q"}]});
            let got = scan_media(r, &body);
            assert!(got.state_items && got.kinds.media().is_empty(), "{got:?}");
            assert!(!got.wire_items, "{got:?}");
            let req = parse_request(r, &body).unwrap();
            assert_eq!(req.messages[0].content.len(), 1, "{body}");
        }
        // An empty or whitespace `result` with an `id` (Codex CLI blanks
        // the image for a model without image input and keeps the `id`):
        // not state, no image, no media kind; an item with no canonical
        // form, passthrough only.
        for result in [json!(""), json!("  ")] {
            let item = json!({"type": "image_generation_call", "id": "ig_1",
                "status": "completed", "result": result});
            assert!(!is_state_item(&item), "{item}");
            let body = json!({"model": "m", "input": [item, {"role": "user", "content": "q"}]});
            let got = scan_media(r, &body);
            assert!(
                !got.state && !got.state_items && !got.responses_only(),
                "{got:?}"
            );
            assert!(got.wire_items && got.passthrough_only(), "{got:?}");
            assert!(got.kinds.media().is_empty(), "{got:?}");
            let req = parse_request(r, &body).unwrap();
            assert_eq!(req.messages[0].content.len(), 1, "{body}");
        }
    }

    /// Input items that point at stored state (`item_reference`, the
    /// type-less `{id}` item, an `image_generation_call` by `id`) have no
    /// canonical form: the scan marks them conversation state and
    /// passthrough only. A reasoning item by `id` with no
    /// `encrypted_content` is neither: it marks
    /// [`MediaShape::reasoning_ids`] only. With `encrypted_content`
    /// (Codex CLI's `store: false` shape), no mark at all; an
    /// `image_generation_call` with its `result` is image media.
    #[test]
    fn responses_stored_state_items_are_scanned() {
        use crate::dialect::scan_media;
        use ApiDialect::{OpenaiChat as C, OpenaiResponses as R};
        let user = json!({"role": "user", "content": [{"type": "input_text", "text": "q"}]});
        for item in [
            json!({"type": "item_reference", "id": "msg_x"}),
            json!({"id": "msg_x"}),
            json!({"type": "image_generation_call", "id": "ig_x"}),
            json!({"type": "image_generation_call", "id": "ig_x", "status": "completed",
                   "result": null}),
        ] {
            let body = json!({"model": "m", "input": [item, user]});
            let got = scan_media(R, &body);
            assert!(got.state && got.state_items && !got.reasoning_ids, "{body}");
            assert!(got.responses_only() && got.passthrough_only(), "{body}");
            assert!(!got.opaque && !got.template && !got.is_empty(), "{body}");
            assert!(got.kinds.media().is_empty(), "{body}");
            assert_eq!(got.responses_only_noun(), Some("conversation state"));
            // Why: parsing drops it (no canonical form), so even a
            // Responses rebuild would send the turn without it.
            let req = parse_request(R, &body).unwrap();
            let built = build_request(R, &req, "m").unwrap().to_string();
            assert!(!built.contains("_x"), "{body}: {built}");
            // It means nothing on another client wire.
            let chat = json!({"model": "m", "messages": [item]});
            assert!(!scan_media(C, &chat).state, "{chat}");
        }
        // Reasoning by `id` with no encrypted content (empty summary, the
        // router's own shape with one, a null `encrypted_content`): its
        // own mark only, never state, never passthrough only.
        for item in [
            json!({"type": "reasoning", "id": "rs_x", "summary": []}),
            json!({"type": "reasoning", "id": "rs_x",
                   "summary": [{"type": "summary_text", "text": "thought"}]}),
            json!({"type": "reasoning", "id": "rs_x", "summary": [], "encrypted_content": null}),
        ] {
            let body = json!({"model": "m", "input": [item, user]});
            let got = scan_media(R, &body);
            assert!(got.reasoning_ids, "{body}");
            assert!(!got.state && !got.state_items, "{body}");
            assert!(!got.responses_only() && !got.passthrough_only(), "{body}");
            assert!(!got.is_empty() && got.kinds.media().is_empty(), "{body}");
            assert_eq!(got.responses_only_noun(), None, "{body}");
            let chat = json!({"model": "m", "messages": [item]});
            assert!(!scan_media(C, &chat).reasoning_ids, "{chat}");
        }
        // An image generation call with its image: no state mark, but
        // (changed deliberately: it used to count as nothing, and the parse
        // dropped it) top-level image media, its decoded size inline.
        let body = json!({"model": "m", "input": [
            {"type": "image_generation_call", "id": "ig_1", "status": "completed",
             "result": "iVBORw0KGgo="}, user]});
        let got = scan_media(R, &body);
        assert!(
            !got.state && !got.state_items && !got.reasoning_ids && !got.wire_items,
            "{got:?}"
        );
        assert!(!got.passthrough_only(), "{got:?}");
        assert_eq!(got.kinds.media(), ModalitySet::of(&[Modality::Image]));
        assert!(got.nested.is_empty(), "{got:?}");
        assert_eq!(got.inline_bytes, 8, "{got:?}");
        // Codex CLI traffic: reasoning replayed by its encrypted content
        // (with or without an id), messages with ids, tool calls. No mark.
        let codex = json!({"model": "m", "store": false, "input": [
            {"type": "message", "id": "msg_1", "role": "user",
             "content": [{"type": "input_text", "text": "q"}]},
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAA"},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "t"}],
             "encrypted_content": "gAAB"},
            {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "f",
             "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"id": "msg_2", "role": "assistant", "content": "a"}
        ]});
        let got = scan_media(R, &codex);
        assert!(
            !got.state && !got.state_items && !got.reasoning_ids,
            "{got:?}"
        );
        assert!(!got.passthrough_only() && got.is_empty(), "{got:?}");
        // Nothing there: none.
        for body in [
            json!({"model": "m", "input": null}),
            json!({"model": "m"}),
            json!({"model": "m", "input": []}),
            json!({"model": "m", "input": [null]}),
            json!({"model": "m", "input": [{"type": "reasoning", "summary": []}]}),
            json!({"model": "m", "input": [{"type": "item_reference", "id": "msg_x"}],
                   "previous_response_id": null}),
        ] {
            let got = scan_media(R, &body);
            let refs = body["input"][0]["type"] == "item_reference";
            assert_eq!(got.state, refs, "{body}");
            assert_eq!(got.state_items, refs, "{body}");
            assert!(!got.reasoning_ids, "{body}");
        }
        // With conversation state fields too: one state, both marks.
        let got = scan_media(
            R,
            &json!({"model": "m", "previous_response_id": "resp_x",
                "input": [{"type": "item_reference", "id": "msg_x"}]}),
        );
        assert!(got.state && got.state_items, "{got:?}");
    }

    #[test]
    fn non_base64_media_data_urls_are_refused() {
        let req = parse_request(
            ApiDialect::OpenaiChat,
            &chat(json!({"type": "video_url", "video_url": {"url": "data:video/mp4,raw"}})),
        )
        .unwrap();
        assert_eq!(
            req.check_media_urls(),
            Err("media data URL is not base64".into())
        );
        let req = parse_request(
            ApiDialect::OpenaiChat,
            &chat(json!({"type": "video_url", "video_url": {"url": "data:;base64,AAAA"}})),
        )
        .unwrap();
        assert!(req.check_media_urls().is_err());
        // A typeless data URL of known bytes is typed from them.
        let req = parse_request(
            ApiDialect::OpenaiChat,
            &chat(
                json!({"type": "video_url", "video_url": {"url": format!("data:;base64,{MP4}")}}),
            ),
        )
        .unwrap();
        assert_eq!(first_media(&req).1, b64("video/mp4", MP4));
        assert_eq!(req.check_media_urls(), Ok(()));
    }

    /// Every §3 cell: `Some(needle)` mapped (the needle must appear in the
    /// part), `None` unmapped.
    #[test]
    fn every_build_cell_maps_or_is_unmapped() {
        use ApiDialect::{
            AnthropicMessages as A, GeminiNative as G, OpenaiChat as C, OpenaiResponses as R,
        };
        use MediaKind::{Audio, File, Pdf, Video};
        let u = "https://x.test/m";
        let oai = MediaSource::ProviderFile {
            provider: FileProvider::Openai,
            id: "file-o".into(),
        };
        let ant = MediaSource::ProviderFile {
            provider: FileProvider::Anthropic,
            id: "file_a".into(),
        };
        let url = MediaSource::Url { url: u.into() };
        let cells: Vec<(ApiDialect, MediaKind, MediaSource, Option<&str>)> = vec![
            (C, Pdf, b64("application/pdf", PDF), Some(PDF)),
            (R, Pdf, b64("application/pdf", PDF), Some(PDF)),
            (A, Pdf, b64("application/pdf", PDF), Some(PDF)),
            (G, Pdf, b64("application/pdf", PDF), Some(PDF)),
            (C, Pdf, url.clone(), None), // prefetch first
            (R, Pdf, url.clone(), Some(u)),
            (A, Pdf, url.clone(), Some(u)),
            (G, Pdf, url.clone(), None), // prefetch first
            (C, Audio, b64("audio/wav", WAV), Some(WAV)),
            (C, Audio, b64("audio/mpeg", WAV), Some("mp3")),
            (C, Audio, b64("audio/ogg", WAV), None),
            (
                R,
                Audio,
                b64("audio/x-wav", WAV),
                Some("\"audio_url\":\"data:audio/wav;base64,UklG"),
            ),
            (
                R,
                Audio,
                b64("audio/mp3", WAV),
                Some("\"audio_url\":\"data:audio/mpeg;base64,UklG"),
            ),
            (R, Audio, b64("audio/ogg", WAV), None),
            (R, Audio, url.clone(), None), // prefetch first
            (R, Audio, b64("audio/flac", WAV), None),
            (A, Audio, b64("audio/wav", WAV), None),
            (G, Audio, b64("audio/ogg", WAV), Some(WAV)),
            (C, Audio, url.clone(), None),
            (A, Audio, url.clone(), None),
            (C, Video, b64("video/mp4", MP4), Some(MP4)),
            (R, Video, b64("video/mp4", MP4), None),
            (A, Video, b64("video/mp4", MP4), None),
            (G, Video, b64("video/mp4", MP4), Some(MP4)),
            (C, Video, url.clone(), Some(u)),
            (R, Video, url.clone(), None),
            (A, Video, url.clone(), None),
            (C, File, b64("application/zip", BLOB), Some(BLOB)),
            (R, File, b64("application/zip", BLOB), Some(BLOB)),
            (A, File, b64("text/plain", TXT), Some("hello doc")),
            (A, File, b64("application/zip", BLOB), None),
            (G, File, b64("application/zip", BLOB), Some(BLOB)),
            (G, File, b64("application/octet-stream", BLOB), None),
            (R, File, url.clone(), Some(u)),
            (A, File, url.clone(), None),
            (C, File, oai.clone(), Some("file-o")),
            (R, File, oai.clone(), Some("file-o")),
            (A, File, oai.clone(), None),
            (G, File, oai.clone(), None),
            (C, File, ant.clone(), None),
            (R, Pdf, ant.clone(), None),
            (A, File, ant.clone(), Some("file_a")),
            (G, File, ant.clone(), None),
        ];
        for (d, kind, source, want) in cells {
            let got = api_part(d, kind, &source, Some("n.bin"));
            match want {
                Some(needle) => {
                    let v = got.unwrap_or_else(|e| panic!("{d:?} {kind:?} {source:?}: {e:?}"));
                    assert!(v.to_string().contains(needle), "{d:?} {kind:?}: {v}");
                }
                None => assert_eq!(
                    got,
                    Err(BuildError::MediaUnmapped { kind }),
                    "{d:?} {kind:?} {source:?}"
                ),
            }
        }
    }

    #[test]
    fn acp_blocks_follow_the_harness_caps_and_never_link_media() {
        let none = PromptCaps::default();
        let all = PromptCaps {
            image: true,
            audio: true,
            embedded_context: true,
        };
        let pdf = b64("application/pdf", PDF);
        let wav = b64("audio/wav", WAV);
        assert_eq!(
            acp_block(MediaKind::Audio, &wav, None, all).unwrap(),
            json!({"type": "audio", "mimeType": "audio/wav", "data": WAV})
        );
        let r = acp_block(MediaKind::Pdf, &pdf, Some("a b.pdf"), all).unwrap();
        assert_eq!(r["type"], "resource");
        assert_eq!(r["resource"]["blob"], PDF);
        assert_eq!(r["resource"]["mimeType"], "application/pdf");
        assert_eq!(r["resource"]["uri"], "attachment:///a_b.pdf");
        for (kind, src) in [(MediaKind::Audio, &wav), (MediaKind::Pdf, &pdf)] {
            assert_eq!(
                acp_block(kind, src, None, none),
                Err(BuildError::MediaUnmapped { kind })
            );
        }
        // A URL is never a `resource_link` (ruling W2-R1); a file id never
        // reaches a harness.
        let url = MediaSource::Url {
            url: "https://x.test/a.pdf".into(),
        };
        assert!(acp_block(MediaKind::Pdf, &url, None, all).is_err());
        let id = MediaSource::ProviderFile {
            provider: FileProvider::Anthropic,
            id: "f".into(),
        };
        assert!(acp_block(MediaKind::File, &id, None, all).is_err());
    }

    #[test]
    fn filenames_and_titles_survive_translation() {
        let body = anthropic(json!({"type": "document", "title": "report.pdf",
            "source": {"type": "base64", "media_type": "application/pdf", "data": PDF}}));
        let req = parse_request(ApiDialect::AnthropicMessages, &body).unwrap();
        let chat = build_request(ApiDialect::OpenaiChat, &req, "m").unwrap();
        assert_eq!(
            chat.pointer("/messages/0/content/1/file/filename"),
            Some(&json!("report.pdf"))
        );
        let resp = build_request(ApiDialect::OpenaiResponses, &req, "m").unwrap();
        assert_eq!(
            resp.pointer("/input/0/content/1/filename"),
            Some(&json!("report.pdf"))
        );
        let back = build_request(ApiDialect::AnthropicMessages, &req, "m").unwrap();
        assert_eq!(
            back.pointer("/messages/0/content/1/title"),
            Some(&json!("report.pdf"))
        );
        // An Anthropic text document round-trips as text.
        let body = anthropic(json!({"type": "document",
            "source": {"type": "text", "media_type": "text/plain", "data": "hello doc"}}));
        let req = parse_request(ApiDialect::AnthropicMessages, &body).unwrap();
        let back = build_request(ApiDialect::AnthropicMessages, &req, "m").unwrap();
        assert_eq!(
            back.pointer("/messages/0/content/1/source"),
            Some(&json!({"type": "text", "media_type": "text/plain", "data": "hello doc"}))
        );
    }

    #[test]
    fn media_in_an_assistant_turn_is_unmapped_not_dropped() {
        let req = CanonicalRequest {
            messages: vec![crate::canonical::CanonMessage {
                role: crate::canonical::Role::Assistant,
                content: vec![ContentPart::Media {
                    kind: MediaKind::Pdf,
                    source: b64("application/pdf", PDF),
                    filename: None,
                }],
            }],
            ..Default::default()
        };
        for d in [
            ApiDialect::OpenaiChat,
            ApiDialect::OpenaiResponses,
            ApiDialect::AnthropicMessages,
        ] {
            assert_eq!(
                build_request(d, &req, "m"),
                Err(BuildError::MediaUnmapped {
                    kind: MediaKind::Pdf
                }),
                "{d:?}"
            );
            // The precheck (before any OAuth credential) agrees.
            assert_eq!(
                precheck(MediaWire::Api(d), &req),
                Err(BuildError::MediaUnmapped {
                    kind: MediaKind::Pdf
                }),
                "{d:?}"
            );
        }
        assert!(build_request(ApiDialect::GeminiNative, &req, "m").is_ok());
        assert!(precheck(MediaWire::Api(ApiDialect::GeminiNative), &req).is_ok());
    }

    /// A client media part and the payload a body built from it must hold
    /// (`needle`: the base64 data, URL or file id; `alt`: the same payload
    /// in the other form a build may give it, as an Anthropic text
    /// document's text becomes base64 on other wires).
    #[derive(Debug, Clone)]
    struct ClientPart {
        client: ApiDialect,
        part: Value,
        needle: &'static str,
        alt: &'static str,
    }

    fn cp(client: ApiDialect, part: Value, needle: &'static str) -> ClientPart {
        ClientPart {
            client,
            part,
            needle,
            alt: needle,
        }
    }

    /// The sources [`client_parts`] knows: inline bytes, a URL, a provider
    /// file id, a text document (plain-text bytes in a file container or an
    /// Anthropic text document).
    const SOURCES: [&str; 4] = ["b64", "url", "id", "text"];

    /// The client parts of `kind` from `source` (see [`SOURCES`]) each wire
    /// can express. No two parts of one wire share a payload, so a build
    /// that keeps one and drops another fails the needle check.
    fn client_parts(kind: MediaKind, source: &str) -> Vec<ClientPart> {
        let (mt, data) = match kind {
            MediaKind::Pdf => ("application/pdf", PDF),
            MediaKind::Audio => ("audio/wav", WAV),
            MediaKind::Video => ("video/mp4", MP4),
            MediaKind::File => ("application/zip", BLOB),
        };
        let (url, name) = match kind {
            MediaKind::Pdf => ("https://x.test/m.pdf", "m.pdf"),
            MediaKind::Audio => ("https://x.test/m.wav", "m.wav"),
            MediaKind::Video => ("https://x.test/m.mp4", "m.mp4"),
            MediaKind::File => ("https://x.test/m.bin", "m.bin"),
        };
        let du = format!("data:{mt};base64,{data}");
        // A file id per kind (one body holds the id parts of every kind).
        let (oai_id, anth_id) = match kind {
            MediaKind::Pdf => ("file-x-pdf", "file_y_pdf"),
            MediaKind::Audio => ("file-x-wav", "file_y_wav"),
            MediaKind::Video => ("file-x-mp4", "file_y_mp4"),
            MediaKind::File => ("file-x-bin", "file_y_bin"),
        };
        use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
        let mut out = Vec::new();
        match source {
            "b64" => {
                // A file container or a document of any kind (audio and
                // video too).
                out.push(cp(
                    C,
                    json!({"type": "file", "file": {"file_data": du, "filename": name}}),
                    data,
                ));
                out.push(cp(
                    R,
                    json!({"type": "input_file", "file_data": du, "filename": name}),
                    data,
                ));
                out.push(cp(
                    A,
                    json!({"type": "document",
                        "source": {"type": "base64", "media_type": mt, "data": data}}),
                    data,
                ));
                // The audio and video parts carry their own payloads, apart
                // from the file containers' above.
                match kind {
                    MediaKind::Audio => {
                        let a = json!({"type": "input_audio",
                            "input_audio": {"data": WAV2, "format": "wav"}});
                        out.push(cp(C, a.clone(), WAV2));
                        out.push(cp(R, a, WAV2));
                        out.push(cp(
                            R,
                            json!({"type": "input_audio",
                                "audio_url": format!("data:audio/wav;base64,{WAV3}")}),
                            WAV3,
                        ));
                    }
                    MediaKind::Video => out.push(cp(
                        C,
                        json!({"type": "video_url",
                            "video_url": {"url": format!("data:video/mp4;base64,{MP4_2}")}}),
                        MP4_2,
                    )),
                    _ => {}
                }
            }
            "url" => {
                // A Responses `file_url` of any kind (a video or audio URL
                // too).
                out.push(cp(R, json!({"type": "input_file", "file_url": url}), url));
                match kind {
                    MediaKind::Video => out.push(cp(
                        C,
                        json!({"type": "video_url", "video_url": {"url": url}}),
                        url,
                    )),
                    MediaKind::Pdf => out.push(cp(
                        A,
                        json!({"type": "document", "source": {"type": "url", "url": url}}),
                        url,
                    )),
                    _ => {}
                }
            }
            "id" => {
                out.push(cp(
                    C,
                    json!({"type": "file", "file": {"file_id": oai_id, "filename": name}}),
                    oai_id,
                ));
                out.push(cp(
                    R,
                    json!({"type": "input_file", "file_id": oai_id, "filename": name}),
                    oai_id,
                ));
                out.push(cp(
                    A,
                    json!({"type": "document", "source": {"type": "file", "file_id": anth_id}}),
                    anth_id,
                ));
            }
            "text" if kind == MediaKind::File => {
                // Plain-text bytes in a file container (an Anthropic text
                // document on that wire) and an Anthropic text document
                // (base64 text/plain on the other wires).
                let txt = format!("data:text/plain;base64,{TXT}");
                for (client, part) in [
                    (
                        C,
                        json!({"type": "file", "file": {"file_data": txt, "filename": "m.txt"}}),
                    ),
                    (
                        R,
                        json!({"type": "input_file", "file_data": txt, "filename": "m.txt"}),
                    ),
                ] {
                    out.push(ClientPart {
                        client,
                        part,
                        needle: TXT,
                        alt: "hello doc",
                    });
                }
                out.push(ClientPart {
                    client: A,
                    part: json!({"type": "document", "source": {
                        "type": "text", "media_type": "text/plain", "data": "hello doc"}}),
                    needle: "hello doc",
                    alt: TXT,
                });
            }
            _ => {}
        }
        out
    }

    /// Where media parts sit in a client body.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Place {
        User,
        /// Responses only: bare parts in `input`, outside any message.
        Bare,
        System,
        Developer,
        Tool,
        Assistant,
    }

    impl Place {
        const ALL: [Place; 6] = [
            Place::User,
            Place::Bare,
            Place::System,
            Place::Developer,
            Place::Tool,
            Place::Assistant,
        ];

        /// Content the parsers flatten to text (tool results, system and
        /// developer content): passthrough only (ruling W2-R2).
        fn flattened(self) -> bool {
            matches!(self, Place::System | Place::Developer | Place::Tool)
        }
    }

    /// A `client` body with `parts` at `place` beside a user "q" (none when
    /// the wire has no such place: Anthropic has no developer role, only
    /// Responses has bare parts).
    fn client_body(client: ApiDialect, place: Place, parts: Vec<Value>) -> Option<Value> {
        use ApiDialect::{OpenaiChat as C, OpenaiResponses as R};
        let q = json!({"role": "user", "content": "q"});
        let with_q = |text: &str| {
            let mut c = vec![json!({"type": text, "text": "q"})];
            c.extend(parts.iter().cloned());
            c
        };
        let role = if place == Place::System {
            "system"
        } else {
            "developer"
        };
        Some(match (client, place) {
            (C, Place::User) => json!({"model": "m", "messages": [
                {"role": "user", "content": with_q("text")}]}),
            (R, Place::User) => json!({"model": "m", "input": [
                {"role": "user", "content": with_q("input_text")}]}),
            (_, Place::User) => json!({"model": "m", "max_tokens": 10, "messages": [
                {"role": "user", "content": with_q("text")}]}),
            (R, Place::Bare) => {
                let mut input = vec![q];
                input.extend(parts);
                json!({"model": "m", "input": input})
            }
            (_, Place::Bare) => return None,
            (C, Place::System | Place::Developer) => {
                json!({"model": "m", "messages": [{"role": role, "content": parts}, q]})
            }
            (C, Place::Tool) => json!({"model": "m", "messages": [q,
                {"role": "assistant", "content": null, "tool_calls": [{"id": "t1",
                    "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "t1", "content": parts}]}),
            (C, Place::Assistant) => json!({"model": "m", "messages": [q,
                {"role": "assistant", "content": parts}]}),
            (R, Place::System | Place::Developer) => {
                json!({"model": "m", "input": [{"role": role, "content": parts}, q]})
            }
            (R, Place::Tool) => json!({"model": "m", "input": [q,
                {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "t1", "output": parts}]}),
            (R, Place::Assistant) => json!({"model": "m", "input": [q,
                {"type": "message", "role": "assistant", "content": parts}]}),
            (_, Place::System) => json!({"model": "m", "max_tokens": 10, "system": parts,
                "messages": [q]}),
            (_, Place::Tool) => json!({"model": "m", "max_tokens": 10, "messages": [q,
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": parts}]}]}),
            (_, Place::Assistant) => json!({"model": "m", "max_tokens": 10, "messages": [q,
                {"role": "assistant", "content": parts}]}),
            (_, Place::Developer) => return None,
        })
    }

    /// One target per upstream wire (every kind verified, file ids opted
    /// in), one per client wire that inlines images (`inline_remote_images`:
    /// not passthrough on chat and Anthropic), the two HTTP OAuth accounts (Claude Code on
    /// Anthropic Messages, Codex on Responses) and three ACP harnesses (no
    /// caps, every cap, audio only).
    const PROPERTY_CFG: &str = r#"
[[api_providers]]
id = "chat"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"
file_ids = true

[[api_providers]]
id = "resp"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
file_ids = true

[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
file_ids = true

[[api_providers]]
id = "gem"
dialect = "gemini_native"
base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "chat-inline"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"
file_ids = true
transforms = { inline_remote_images = true }

[[api_providers]]
id = "resp-inline"
dialect = "openai_responses"
base_url = "http://127.0.0.1:9"
file_ids = true
transforms = { inline_remote_images = true }

[[api_providers]]
id = "anth-inline"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
file_ids = true
transforms = { inline_remote_images = true }

[[accounts]]
id = "cc-oauth"
provider = "claude_code"
http_oauth_enabled = true

[[accounts]]
id = "cx-oauth"
provider = "codex"
http_oauth_enabled = true

[[accounts]]
id = "ag-none"
provider = "antigravity"

[[accounts]]
id = "ag-full"
provider = "antigravity"

[[accounts]]
id = "ag-audio"
provider = "antigravity"

[subscriptions.antigravity.acp_input_modalities]
"*" = ["text", "image", "pdf", "audio", "video", "file"]

[[models]]
model = "m"
input_modalities = ["text", "image", "pdf", "audio", "video", "file"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["chat", "resp", "anth", "gem", "chat-inline", "resp-inline", "anth-inline"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex" }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }
"#;

    /// The property test's router: config, caps board and the targets with
    /// the wire each is built for.
    struct Bench {
        cfg: pill_router_core::RouterConfig,
        board: pill_router_core::modality::PromptCapsBoard,
        targets: Vec<(&'static str, MediaWire)>,
    }

    impl Bench {
        fn new() -> Self {
            let cfg = pill_router_core::RouterConfig::parse(PROPERTY_CFG).unwrap();
            let board = pill_router_core::modality::PromptCapsBoard::new();
            let all_caps = PromptCaps {
                image: true,
                audio: true,
                embedded_context: true,
            };
            let audio_caps = PromptCaps {
                image: true,
                audio: true,
                embedded_context: false,
            };
            board.set("ag-none", PromptCaps::default());
            board.set("ag-full", all_caps);
            board.set("ag-audio", audio_caps);
            use ApiDialect::{
                AnthropicMessages as A, GeminiNative as G, OpenaiChat as C, OpenaiResponses as R,
            };
            let targets = vec![
                ("api:chat", MediaWire::Api(C)),
                ("api:resp", MediaWire::Api(R)),
                ("api:anth", MediaWire::Api(A)),
                ("api:gem", MediaWire::Api(G)),
                ("api:chat-inline", MediaWire::Api(C)),
                ("api:resp-inline", MediaWire::Api(R)),
                ("api:anth-inline", MediaWire::Api(A)),
                ("acct:cc-oauth", MediaWire::Api(A)),
                ("acct:cx-oauth", MediaWire::Api(R)),
                ("acct:ag-none", MediaWire::Acp(PromptCaps::default())),
                ("acct:ag-full", MediaWire::Acp(all_caps)),
                ("acct:ag-audio", MediaWire::Acp(audio_caps)),
            ];
            Bench {
                cfg,
                board,
                targets,
            }
        }
    }

    /// What the property test saw, overall and per target.
    #[derive(Debug, Default)]
    struct Tally {
        checked: usize,
        passthrough: usize,
        mapped: usize,
        mapped_multi: usize,
        unmapped: usize,
        unplanned: usize,
        mapped_by_target: std::collections::BTreeMap<&'static str, usize>,
        mapped_multi_by_target: std::collections::BTreeMap<&'static str, usize>,
        /// Mapped bodies from an Anthropic Messages client, per target: the
        /// per-target counts above cannot tell which client wire a body
        /// came from.
        mapped_from_anth_by_target: std::collections::BTreeMap<&'static str, usize>,
        mapped_multi_from_anth_by_target: std::collections::BTreeMap<&'static str, usize>,
    }

    /// The media kinds of `req`'s parts.
    fn media_kinds_of(req: &CanonicalRequest) -> Vec<MediaKind> {
        req.messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|p| match p {
                ContentPart::Media { kind, .. } => Some(*kind),
                _ => None,
            })
            .collect()
    }

    /// The property for one body: `parts` (all of wire `client`) at
    /// `place`, against every target of `bench`.
    fn check_body(
        bench: &Bench,
        client: ApiDialect,
        place: Place,
        parts: &[ClientPart],
        what: &str,
        tally: &mut Tally,
    ) {
        use crate::dialect::scan_media;
        use crate::media::{can_carry, passes_through};
        use base64::Engine as _;
        let Some(body) = client_body(
            client,
            place,
            parts.iter().map(|p| p.part.clone()).collect(),
        ) else {
            return;
        };
        let sent = body.to_string();
        for p in parts {
            assert_eq!(p.client, client);
            assert!(sent.contains(p.needle), "{what}: {sent}");
        }
        // Each part's payload is its own: no needle (or alt) of one part
        // contains another's, so a build that keeps one part and drops
        // another fails the check below.
        for (i, p) in parts.iter().enumerate() {
            for (j, o) in parts.iter().enumerate() {
                if i != j {
                    for mine in [p.needle, p.alt] {
                        for theirs in [o.needle, o.alt] {
                            assert!(!mine.contains(theirs), "{what}: {p:?} shares with {o:?}");
                        }
                    }
                }
            }
        }
        // What the router plans on: the body as sent.
        let shape = scan_media(client, &body);
        for (key, wire) in &bench.targets {
            tally.checked += 1;
            let at = format!("{client:?} {place:?} {what} → {key}");
            if passes_through(&bench.cfg, client, key) {
                tally.passthrough += 1;
                continue; // the original body, verbatim
            }
            if !can_carry(&bench.cfg, Some(&bench.board), "m", client, key, &shape) {
                tally.unplanned += 1;
                continue;
            }
            // Flattened content never reaches a translation.
            assert!(!place.flattened(), "planned a translation: {at}");
            // The request as the engine prechecks it: before any fetch.
            let before = parse_request(client, &body).unwrap();
            assert_eq!(media_kinds_of(&before).len(), parts.len(), "{at}");
            // The router's prefetch: each URL on a prefetch cell becomes
            // its own fetched bytes.
            let mut req = before.clone();
            let mut fetched = std::collections::HashMap::new();
            for (k, src) in req.media_mut() {
                let url = match &*src {
                    MediaSource::Url { url } if needs_prefetch(*wire, k) => url.clone(),
                    _ => continue,
                };
                let media_type = match k {
                    MediaKind::Pdf => "application/pdf",
                    MediaKind::Audio => "audio/wav",
                    MediaKind::Video => "video/mp4",
                    MediaKind::File => "application/zip",
                };
                let data =
                    base64::engine::general_purpose::STANDARD.encode(format!("fetched {url}"));
                *src = b64(media_type, &data);
                fetched.insert(url, data);
            }
            let built = match wire {
                MediaWire::Api(d) => build_request(*d, &req, "m"),
                MediaWire::Acp(c) => acp_prompt_for_test(&req, *c),
            };
            match built {
                Ok(v) => {
                    let text = v.to_string();
                    // Every payload of the original body.
                    for p in parts {
                        let (want, alt) = match fetched.get(p.needle) {
                            Some(f) => (f.as_str(), f.as_str()),
                            None => (p.needle, p.alt),
                        };
                        assert!(
                            text.contains(want) || text.contains(alt),
                            "dropped {want}: {at}: {text}"
                        );
                    }
                    assert!(text.contains('q'), "{at}");
                    // The direction the engine relies on: a build that maps
                    // passed the precheck on the request before the fetch.
                    assert_eq!(precheck(*wire, &before), Ok(()), "{at}");
                    tally.mapped += 1;
                    if parts.len() > 1 {
                        tally.mapped_multi += 1;
                        *tally.mapped_multi_by_target.entry(*key).or_default() += 1;
                    }
                    *tally.mapped_by_target.entry(*key).or_default() += 1;
                    if client == ApiDialect::AnthropicMessages {
                        *tally.mapped_from_anth_by_target.entry(*key).or_default() += 1;
                        if parts.len() > 1 {
                            *tally
                                .mapped_multi_from_anth_by_target
                                .entry(*key)
                                .or_default() += 1;
                        }
                    }
                }
                Err(BuildError::MediaUnmapped { kind: k }) => {
                    // The kind of a part as parsed (an Anthropic file-id
                    // document is a `file`).
                    assert!(media_kinds_of(&req).contains(&k), "{at}: {k:?}");
                    // The precheck agrees with the build.
                    assert!(precheck(*wire, &req).is_err(), "{at}");
                    tally.unmapped += 1;
                }
                Err(e) => panic!("{at}: {e:?}"),
            }
        }
    }

    /// Never a silent drop, checked against the original body: for every
    /// client wire × place (user, bare, system/developer, tool, assistant)
    /// × target (each upstream wire, a same-dialect provider that is not
    /// passthrough, the HTTP OAuth accounts, an ACP harness with and
    /// without caps) × kind × source, and for bodies of several parts, a
    /// target the router plans ([`crate::media::can_carry`] on
    /// [`crate::dialect::scan_media`] of the body as sent) either gets a
    /// built body holding every media payload of that original body (after
    /// the router's prefetch where the cell says so; and then the precheck
    /// on the request before the fetch passed), or the build skips it
    /// (`MediaUnmapped`, and the precheck agrees). A target not planned is
    /// skipped too; same-dialect passthrough sends the body verbatim. No
    /// third outcome.
    #[test]
    fn never_a_silent_drop() {
        use crate::dialect::{MediaShape, scan_media};
        use crate::media::can_carry;
        use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
        let bench = Bench::new();
        let mut tally = Tally::default();
        // One part per body.
        for kind in MediaKind::ALL {
            for source in SOURCES {
                for p in client_parts(kind, source) {
                    let shape = scan_media(
                        p.client,
                        &client_body(p.client, Place::User, vec![p.part.clone()]).unwrap(),
                    );
                    assert!(
                        shape.kinds.contains(kind.modality()) || source == "id" && p.client == A,
                        "{p:?}: {shape:?}"
                    );
                    for place in Place::ALL {
                        let what = format!("{kind:?} {source}");
                        check_body(
                            &bench,
                            p.client,
                            place,
                            std::slice::from_ref(&p),
                            &what,
                            &mut tally,
                        );
                    }
                }
            }
        }
        // Several parts per body: every inline part of a wire, every part of
        // one kind, every part of a wire, and the groups without file ids or
        // video that reach the wires carrying fewer kinds (Anthropic: PDF and
        // text documents; an ACP harness with audio only; Responses: no
        // video).
        for client in [C, R, A] {
            let of = |kinds: &[MediaKind], sources: &[&str]| -> Vec<ClientPart> {
                kinds
                    .iter()
                    .flat_map(|&k| sources.iter().flat_map(move |&s| client_parts(k, s)))
                    .filter(|p| p.client == client)
                    .collect()
            };
            let mut groups = vec![
                (
                    "inline, every kind".to_string(),
                    of(&MediaKind::ALL[..], &["b64"][..]),
                ),
                (
                    "every part".to_string(),
                    of(&MediaKind::ALL[..], &SOURCES[..]),
                ),
            ];
            for kind in MediaKind::ALL {
                groups.push((
                    format!("every {kind:?} part"),
                    of(&[kind][..], &SOURCES[..]),
                ));
            }
            use MediaKind::{Audio, File, Pdf};
            groups.push((
                "no ids or video".to_string(),
                of(&[Pdf, Audio, File][..], &["b64", "url", "text"][..]),
            ));
            let mut docs = of(&[Pdf][..], &["b64", "url"][..]);
            docs.extend(of(&[File][..], &["text"][..]));
            groups.push(("PDF and text documents, no ids".to_string(), docs));
            groups.push((
                "audio, no ids".to_string(),
                of(&[Audio][..], &["b64", "url"][..]),
            ));
            for (what, parts) in groups {
                if parts.len() < 2 {
                    continue;
                }
                for place in Place::ALL {
                    check_body(&bench, client, place, &parts, &what, &mut tally);
                }
            }
        }
        eprintln!("never_a_silent_drop: {tally:?}");
        let t = &tally;
        assert!(
            t.checked > 1500
                && t.passthrough > 200
                && t.mapped > 150
                && t.mapped_multi > 10
                && t.unmapped > 50
                && t.unplanned > 400,
            "{t:?}"
        );
        // Every target but the harness with no caps serves some body, and
        // some body of several parts.
        for (key, _) in &bench.targets {
            let n = t.mapped_by_target.get(key).copied().unwrap_or(0);
            assert_eq!(n > 0, *key != "acct:ag-none", "{key}: {t:?}");
            let n = t.mapped_multi_by_target.get(key).copied().unwrap_or(0);
            assert_eq!(n > 0, *key != "acct:ag-none", "multi {key}: {t:?}");
        }
        // The Anthropic → Responses direction: every Responses target (a
        // custom API, its inline-only twin, the Codex OAuth account) maps
        // some Anthropic client body, and some body of several parts.
        let resp: Vec<_> = bench
            .targets
            .iter()
            .filter(|(_, w)| *w == MediaWire::Api(R))
            .map(|(key, _)| *key)
            .collect();
        assert_eq!(resp.len(), 3, "{resp:?}");
        for key in resp {
            let n = t.mapped_from_anth_by_target.get(key).copied().unwrap_or(0);
            assert!(n > 0, "anth → {key}: {t:?}");
            let n = t
                .mapped_multi_from_anth_by_target
                .get(key)
                .copied()
                .unwrap_or(0);
            assert!(n > 0, "anth multi → {key}: {t:?}");
        }

        // A Responses stored prompt (with and without media variables):
        // only a Responses API provider is planned (a subscription never,
        // Codex HTTP OAuth included), and it gets the template whole;
        // media in a variable are opaque, so passthrough only (which a
        // provider that inlines images is too). Every other wire is unplanned,
        // and an API build for one is refused, never sent without the
        // template.
        let du = format!("data:application/pdf;base64,{PDF}");
        let input = json!([{"role": "user", "content": [{"type": "input_text", "text": "q"}]}]);
        for vars in [
            json!({"who": "reader"}),
            json!({"doc": {"type": "input_file", "file_data": du, "filename": "a.pdf"}}),
            json!({"pic": {"type": "input_image", "image_url": "https://example.com/a.png"}}),
        ] {
            let body = json!({"model": "m", "input": input,
                "prompt": {"id": "pmpt_x", "version": "2", "variables": vars}});
            let r = ApiDialect::OpenaiResponses;
            let shape = scan_media(r, &body);
            assert!(shape.template, "{body}");
            let req = parse_request(r, &body).unwrap();
            for (key, wire) in &bench.targets {
                let at = format!("prompt → {key} {vars}");
                let planned = can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape);
                let expected = matches!(*key, "api:resp" | "api:resp-inline");
                assert_eq!(planned, expected, "{at}");
                match wire {
                    MediaWire::Api(d) => match build_request(*d, &req, "m") {
                        Ok(v) => {
                            assert_eq!(*d, r, "{at}");
                            assert_eq!(v["prompt"], body["prompt"], "{at}");
                        }
                        Err(BuildError::Invalid(m)) => {
                            assert_ne!(*d, r, "{at}");
                            assert!(m.contains("stored prompt"), "{at}: {m}");
                        }
                        Err(e) => panic!("{at}: {e:?}"),
                    },
                    // A harness has no form for it: never planned (the
                    // engine's safety net skips it too).
                    MediaWire::Acp(_) => assert!(!planned, "{at}"),
                }
            }
        }

        // Responses conversation state (`previous_response_id`,
        // `conversation`), text only or with a PDF: only a Responses API
        // provider is planned (never Codex HTTP OAuth, which stores
        // nothing, nor any other subscription or harness), and it gets the
        // field as sent. Every other wire is unplanned, and an API build
        // for one is refused, never sent without the state.
        let pdf_part = json!({"type": "input_file", "file_data": du, "filename": "a.pdf"});
        let text_part = json!({"type": "input_text", "text": "q"});
        let contents = [json!([text_part.clone()]), json!([text_part, pdf_part])];
        for (field, value) in [
            ("previous_response_id", json!("resp_x")),
            ("conversation", json!("conv_x")),
            ("conversation", json!({"id": "conv_x"})),
        ] {
            for content in &contents {
                let mut body =
                    json!({"model": "m", "input": [{"role": "user", "content": content}]});
                body[field] = value.clone();
                let r = ApiDialect::OpenaiResponses;
                let shape = scan_media(r, &body);
                assert!(shape.state && !shape.passthrough_only(), "{body}");
                let req = parse_request(r, &body).unwrap();
                for (key, wire) in &bench.targets {
                    let at = format!("{field} → {key} {content}");
                    let planned = can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape);
                    let expected = matches!(*key, "api:resp" | "api:resp-inline");
                    assert_eq!(planned, expected, "{at}");
                    match wire {
                        MediaWire::Api(d) => match build_request(*d, &req, "m") {
                            Ok(v) => {
                                assert_eq!(*d, r, "{at}");
                                assert_eq!(v[field], body[field], "{at}");
                                // Its media is kept too.
                                assert_eq!(
                                    v.to_string().contains(PDF),
                                    content.to_string().contains(PDF),
                                    "{at}"
                                );
                            }
                            Err(BuildError::Invalid(m)) => {
                                assert_ne!(*d, r, "{at}");
                                assert!(m.contains("conversation state"), "{at}: {m}");
                            }
                            Err(e) => panic!("{at}: {e:?}"),
                        },
                        MediaWire::Acp(_) => assert!(!planned, "{at}"),
                    }
                }
            }
        }

        // Input items that point at stored state (`item_reference`, the
        // type-less `{id}` item, an `image_generation_call` by `id`), text
        // only or with a PDF: no canonical form holds them (a parse drops
        // them, so every build would), so only a Responses API provider is
        // planned, one that inlines images too. Not Codex HTTP OAuth
        // (passthrough, but it stores nothing), no other wire and no harness.
        let items = [
            json!({"type": "item_reference", "id": "msg_x"}),
            json!({"id": "msg_x"}),
            json!({"type": "image_generation_call", "id": "ig_x"}),
        ];
        let mut served = 0;
        for item in &items {
            for content in &contents {
                let body = json!({"model": "m", "input": [
                    item, {"role": "user", "content": content}]});
                let r = ApiDialect::OpenaiResponses;
                let shape = scan_media(r, &body);
                assert!(shape.state && shape.passthrough_only(), "{body}");
                for (key, _) in &bench.targets {
                    let at = format!("{item} → {key} {content}");
                    let planned = can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape);
                    let expected = matches!(*key, "api:resp" | "api:resp-inline");
                    assert_eq!(planned, expected, "{at}");
                    if planned {
                        // The body as sent, verbatim.
                        assert!(crate::media::passes_through(&bench.cfg, r, key), "{at}");
                        served += 1;
                    }
                }
            }
        }
        assert_eq!(served, 2 * items.len() * contents.len());

        // A reasoning item by `id` (the router's own shape: a summary, no
        // `encrypted_content`), text only or with a PDF: planned on every
        // target that takes the same request without it, except Codex HTTP
        // OAuth, which would send it on without the reasoning it points at.
        // Every other target gets it as thinking (or, passthrough, verbatim).
        let reasoning = json!({"type": "reasoning", "id": "rs_x",
            "summary": [{"type": "summary_text", "text": "thought"}]});
        let r = ApiDialect::OpenaiResponses;
        for content in &contents {
            let plain = json!({"model": "m", "input": [{"role": "user", "content": content}]});
            let body = json!({"model": "m", "input": [
                reasoning, {"role": "user", "content": content}]});
            let shape = scan_media(r, &body);
            let plain = scan_media(r, &plain);
            assert!(shape.reasoning_ids && !shape.state && !shape.passthrough_only());
            assert_eq!(
                MediaShape {
                    reasoning_ids: false,
                    ..shape
                },
                plain
            );
            let mut planned_on = Vec::new();
            for (key, _) in &bench.targets {
                let at = format!("reasoning → {key} {content}");
                let planned = can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape);
                let takes = can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &plain);
                let refused = *key == "acct:cx-oauth";
                assert_eq!(planned, takes && !refused, "{at}");
                if planned {
                    planned_on.push(*key);
                }
            }
            for key in ["api:resp", "api:resp-inline"] {
                assert!(planned_on.contains(&key), "{content}: {planned_on:?}");
            }
            if !content.to_string().contains(PDF) {
                // Text only: every target but the one.
                assert_eq!(planned_on.len(), bench.targets.len() - 1, "{planned_on:?}");
                for key in ["api:anth", "api:chat", "acct:cc-oauth", "acct:ag-none"] {
                    assert!(planned_on.contains(&key), "{key}: {planned_on:?}");
                }
            }
        }

        // Input items with no canonical form (`custom_tool_call`, the
        // compaction item, `mcp_call`), text only or with a PDF: a parse
        // drops them, so only a passthrough Responses target is planned: an
        // API provider (one that inlines images too) and Codex HTTP OAuth (no
        // state is pointed at, so its `store: false` loses nothing). No other
        // wire, no harness.
        let items = [
            json!({"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch",
                   "input": "*** Begin Patch"}),
            json!({"type": "compaction", "id": "cmp_1", "encrypted_content": "gAAAcmp"}),
            json!({"type": "mcp_call", "id": "mcp_1", "server_label": "s", "name": "t",
                   "arguments": "{}"}),
        ];
        for item in &items {
            for content in &contents {
                let body = json!({"model": "m", "input": [
                    item, {"role": "user", "content": content}]});
                let shape = scan_media(r, &body);
                assert!(shape.wire_items && shape.passthrough_only(), "{body}");
                let mut planned_on = Vec::new();
                for (key, _) in &bench.targets {
                    if can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape) {
                        assert!(crate::media::passes_through(&bench.cfg, r, key), "{key}");
                        planned_on.push(*key);
                    }
                }
                let want = ["api:resp", "api:resp-inline", "acct:cx-oauth"];
                assert_eq!(planned_on, want, "{body}");
            }
        }

        // An image generation call with its image (the router's output,
        // resent): image media, so planned wherever the same body with an
        // image is, and every planned API build carries the image as user
        // input. Never dropped.
        let img = "iVBORw0KGgoAAAANSUhEUgAAAAE=";
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "draw q"}]},
            {"type": "image_generation_call", "id": "ig_1", "status": "completed",
             "output_format": "png", "result": img},
            {"role": "user", "content": [{"type": "input_text", "text": "bluer"}]}]});
        let shape = scan_media(r, &body);
        assert!(shape.kinds.contains(Modality::Image) && !shape.passthrough_only());
        let req = parse_request(r, &body).unwrap();
        let mut built_on = 0;
        for (key, wire) in &bench.targets {
            let at = format!("image_generation_call → {key}");
            if !can_carry(&bench.cfg, Some(&bench.board), "m", r, key, &shape) {
                continue;
            }
            if let MediaWire::Api(d) = wire {
                let v = build_request(*d, &req, "m").unwrap();
                assert!(v.to_string().contains(img), "{at}: {v}");
                built_on += 1;
            }
        }
        assert!(built_on >= 6, "{built_on}");
    }

    /// The ACP mapping as the harness backend applies it (each part through
    /// [`acp_block`]), for the property test.
    fn acp_prompt_for_test(req: &CanonicalRequest, caps: PromptCaps) -> Result<Value, BuildError> {
        let mut blocks = vec![json!({"type": "text", "text": req.prompt_text()})];
        for m in &req.messages {
            for p in &m.content {
                if let ContentPart::Media {
                    kind,
                    source,
                    filename,
                } = p
                {
                    blocks.push(acp_block(*kind, source, filename.as_deref(), caps)?);
                }
            }
        }
        Ok(Value::Array(blocks))
    }

    /// The canonical turns of `req`, compactly: `User[q, img]`,
    /// `Asst[tu c1, tr c1, thinking]`.
    fn turns(req: &CanonicalRequest) -> Vec<String> {
        use crate::canonical::Role;
        req.messages
            .iter()
            .map(|m| {
                let parts: Vec<String> = m
                    .content
                    .iter()
                    .map(|p| match p {
                        ContentPart::Text { text } => text.clone(),
                        ContentPart::Image { .. } => "img".into(),
                        ContentPart::Thinking { .. } => "thinking".into(),
                        ContentPart::ToolUse { id, .. } => format!("tu {id}"),
                        ContentPart::ToolResult { tool_use_id, .. } => format!("tr {tool_use_id}"),
                        other => format!("{other:?}"),
                    })
                    .collect();
                let role = if m.role == Role::User { "User" } else { "Asst" };
                format!("{role}[{}]", parts.join(", "))
            })
            .collect()
    }

    /// A Responses `refusal` part (the router's own output, resent) parses
    /// to assistant text, exactly as sent; an empty, whitespace or
    /// non-string one to nothing. A same-origin rebuild sends it as
    /// `output_text`. Before, the parse dropped it with no mark.
    #[test]
    fn responses_refusal_parts_parse_to_assistant_text() {
        let r = ApiDialect::OpenaiResponses;
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "q"},
            {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
             "content": [{"type": "output_text", "text": "a", "annotations": []},
                         {"type": "refusal", "refusal": "No."}]}]});
        let req = parse_request(r, &body).unwrap();
        assert_eq!(turns(&req), ["User[q]", "Asst[a, No.]"]);
        for refusal in [json!(""), json!("  "), json!(7), json!(null)] {
            let body = json!({"model": "m", "input": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "output_text", "text": "a"},
                    {"type": "refusal", "refusal": refusal}]}]});
            let req = parse_request(r, &body).unwrap();
            assert_eq!(turns(&req), ["User[q]", "Asst[a]"], "{body}");
        }
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": [{"type": "refusal"}]}]});
        assert_eq!(turns(&parse_request(r, &body).unwrap()), ["User[q]"]);
        // A same-origin rebuild: `output_text` with the same text.
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "q"},
            {"type": "message", "role": "assistant",
             "content": [{"type": "refusal", "refusal": "No."}]},
            {"role": "user", "content": "why"}]});
        let req = parse_request(r, &body).unwrap();
        let built = build_request(r, &req, "m").unwrap();
        let asst = &built["input"][1];
        assert_eq!(asst["role"], "assistant", "{built}");
        assert_eq!(
            asst["content"],
            json!([{"type": "output_text", "text": "No."}]),
            "{built}"
        );
    }

    /// A `refusal` part in a `system` / `developer` message joins the
    /// system text, exactly as sent; an empty one carries nothing.
    #[test]
    fn responses_refusal_in_system_message_joins_system_text() {
        let r = ApiDialect::OpenaiResponses;
        for (refusal, want) in [
            (json!("No."), "a\nNo."),
            (json!(""), "a"),
            (json!("  "), "a"),
            (json!(null), "a"),
        ] {
            for role in ["developer", "system"] {
                let body = json!({"model": "m", "input": [
                    {"type": "message", "role": role, "content": [
                        {"type": "input_text", "text": "a"},
                        {"type": "refusal", "refusal": refusal}]},
                    {"role": "user", "content": "q"}]});
                let req = parse_request(r, &body).unwrap();
                assert_eq!(req.system.as_deref(), Some(want), "{body}");
            }
        }
    }

    /// A Chat assistant's `refusal` (the field, after any content and
    /// before tool calls, or a `refusal` content part, in place) parses to
    /// assistant text; an empty one to nothing.
    #[test]
    fn chat_refusals_parse_to_assistant_text() {
        let c = ApiDialect::OpenaiChat;
        let user = json!({"role": "user", "content": "q"});
        for (asst, want) in [
            (
                json!({"role": "assistant", "content": null, "refusal": "No."}),
                "Asst[No.]",
            ),
            (
                json!({"role": "assistant", "content": "a", "refusal": "No.",
                       "tool_calls": [{"id": "c1", "type": "function",
                                       "function": {"name": "f", "arguments": "{}"}}]}),
                "Asst[a, No., tu c1]",
            ),
            (
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": "a"},
                    {"type": "refusal", "refusal": "No."},
                    {"type": "text", "text": "b"}]}),
                "Asst[a, No., b]",
            ),
            (
                json!({"role": "assistant", "content": "a", "refusal": ""}),
                "Asst[a]",
            ),
            (
                json!({"role": "assistant", "content": [
                    {"type": "text", "text": "a"}, {"type": "refusal", "refusal": " "}]}),
                "Asst[a]",
            ),
        ] {
            let body = json!({"model": "m", "messages": [user, asst]});
            let req = parse_request(c, &body).unwrap();
            assert_eq!(turns(&req), ["User[q]", want], "{body}");
        }
    }

    /// Message content parts with no canonical form (a default-deny
    /// allow-list: any type outside it, a non-string one, in a message of
    /// any role) mark [`MediaShape::wire_items`]: passthrough only, never
    /// state. `refusal`, every allow-listed type, a part with no type and
    /// a string `content` mark nothing.
    #[test]
    fn responses_unknown_content_parts_are_passthrough_only() {
        use crate::dialect::{is_uncanonical_part, scan_media};
        let r = ApiDialect::OpenaiResponses;
        let user = json!({"role": "user", "content": "q"});
        for part in [
            json!({"type": "future_part", "data": 1}),
            json!({"type": "output_audio", "data": "AAAA", "transcript": "hi"}),
            json!({"type": 7, "text": "x"}),
        ] {
            assert!(is_uncanonical_part(&part), "{part}");
            for role in ["user", "assistant", "developer", "system"] {
                for ty in [Some("message"), None] {
                    let mut item = json!({"role": role,
                        "content": [{"type": "input_text", "text": "a"}, part]});
                    if let Some(t) = ty {
                        item["type"] = json!(t);
                    }
                    let body = json!({"model": "m", "input": [user, item]});
                    let got = scan_media(r, &body);
                    assert!(got.wire_items && got.passthrough_only(), "{body}");
                    assert!(!got.state && !got.state_items, "{body}");
                    assert!(!got.responses_only() && !got.is_empty(), "{body}");
                }
            }
        }
        for part in [
            json!({"type": "input_text", "text": "a"}),
            json!({"type": "output_text", "text": "a"}),
            json!({"type": "text", "text": "a"}),
            json!({"type": "refusal", "refusal": "No."}),
            json!({"type": "input_image", "image_url": "https://x/a.png"}),
            json!({"type": "input_file", "file_data": format!("data:application/pdf;base64,{PDF}"),
                   "filename": "a.pdf"}),
            json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "wav"}}),
            json!({"text": "a"}),
            json!({"type": null, "text": "a"}),
        ] {
            assert!(!is_uncanonical_part(&part), "{part}");
            for role in ["user", "assistant", "developer"] {
                let item = json!({"type": "message", "role": role, "content": [part]});
                let body = json!({"model": "m", "input": [user, item]});
                assert!(!scan_media(r, &body).wire_items, "{body}");
            }
        }
        let body = json!({"model": "m", "input": [
            user, {"role": "assistant", "content": "a"}]});
        assert!(!scan_media(r, &body).wire_items, "{body}");
        // A non-message item's `content` is not checked: a replayed
        // `reasoning` item with `reasoning_text` content stays unmarked.
        let body = json!({"model": "m", "input": [
            user, {"type": "reasoning", "id": "rs_1", "summary": [],
                   "encrypted_content": "gAAA",
                   "content": [{"type": "reasoning_text", "text": "t"}]}]});
        assert!(!scan_media(r, &body).wire_items, "{body}");
    }

    /// Held images (a resent `image_generation_call` with its `result`)
    /// wait for their turn to end. An item that adds no part (an empty
    /// message, a `system` / `developer` one, another image) never flushes
    /// them. They flush at the end of `input`; before a user-role message;
    /// and before any other item but a `function_call_output` when the last
    /// placed turn is not an assistant turn, except a `reasoning` item whose
    /// next part-adding item (past further `reasoning`) is a
    /// `function_call_output`: a writer may drop that reasoning, joining the
    /// results around it into one turn. So an image never lands between an
    /// assistant turn's tool calls and their results on the wire.
    #[test]
    fn held_images_flush_at_turn_boundaries_only() {
        let r = ApiDialect::OpenaiResponses;
        let q = json!({"role": "user", "content": "q"});
        let fc = |id: &str| {
            json!({"type": "function_call", "call_id": id, "name": "f",
                                   "arguments": "{}"})
        };
        let fco = |id: &str| {
            json!({"type": "function_call_output", "call_id": id,
                                    "output": "ok"})
        };
        let igc = json!({"type": "image_generation_call", "id": "ig_1",
                         "result": "iVBORw0KGgo="});
        let msg = |role: &str, text: &str| {
            json!({"type": "message", "role": role,
            "content": [{"type": "output_text", "text": text}]})
        };
        let reasoning = json!({"type": "reasoning", "summary": [],
                               "encrypted_content": "gAAA"});
        let unsigned = json!({"type": "reasoning", "summary": []});
        let empty_user = |content: Option<Value>| {
            let mut m = json!({"type": "message", "role": "user"});
            if let Some(c) = content {
                m["content"] = c;
            }
            m
        };
        // A reasoning item between parallel outputs is dropped by a writer
        // that cannot replay it, so its results become one turn: the image
        // waits past them.
        let mut rows = vec![];
        for r in [&unsigned, &reasoning] {
            rows.push((
                json!([fc("c1"), fc("c2"), igc, fco("c1"), r, fco("c2")]),
                vec![
                    "Asst[tu c1, tu c2]",
                    "User[tr c1]",
                    "Asst[thinking]",
                    "User[tr c2, img]",
                ],
                None,
            ));
        }
        rows.push((
            json!([
                fc("c1"),
                fc("c2"),
                igc,
                fco("c1"),
                unsigned,
                reasoning,
                fco("c2")
            ]),
            vec![
                "Asst[tu c1, tu c2]",
                "User[tr c1]",
                "Asst[thinking, thinking]",
                "User[tr c2, img]",
            ],
            None,
        ));
        // A second image between the reasoning and the output: the
        // lookahead skips it, and both wait past the output.
        rows.push((
            json!([
                fc("c1"),
                fc("c2"),
                igc,
                fco("c1"),
                reasoning,
                igc,
                fco("c2")
            ]),
            vec![
                "Asst[tu c1, tu c2]",
                "User[tr c1]",
                "Asst[thinking]",
                "User[tr c2, img, img]",
            ],
            None,
        ));
        // An item that adds no part never flushes.
        for m in [
            empty_user(Some(json!([]))),
            empty_user(Some(Value::Null)),
            empty_user(None),
            json!({"role": "user"}),
            json!({"role": "user", "content": []}),
        ] {
            rows.push((
                json!([fc("c1"), igc, m, fco("c1")]),
                vec!["Asst[tu c1]", "User[tr c1, img]"],
                None,
            ));
        }
        rows.push((
            json!([
                fc("c1"),
                fc("c2"),
                igc,
                fco("c1"),
                {"type": "message", "role": "assistant", "content": []},
                fco("c2")
            ]),
            vec!["Asst[tu c1, tu c2]", "User[tr c1, tr c2, img]"],
            None,
        ));
        // A system message (no turn) between parallel outputs.
        rows.push((
            json!([
                fc("c1"),
                fc("c2"),
                igc,
                fco("c1"),
                msg("system", "s"),
                fco("c2")
            ]),
            vec!["Asst[tu c1, tu c2]", "User[tr c1, tr c2, img]"],
            Some("s"),
        ));
        // A reasoning item followed by anything but an output: the image
        // flushes before it.
        rows.push((
            json!([fc("c1"), igc, fco("c1"), reasoning, {"role": "user", "content": "u"}]),
            vec![
                "Asst[tu c1]",
                "User[tr c1, img]",
                "Asst[thinking]",
                "User[u]",
            ],
            None,
        ));
        for (input, want, system) in rows.into_iter().chain([
            // A: an assistant message between the call and its output.
            (
                json!([q, fc("c1"), igc, msg("assistant", "done"), fco("c1")]),
                vec!["User[q]", "Asst[tu c1, done]", "User[tr c1, img]"],
                None,
            ),
            // B: a developer message there.
            (
                json!([q, fc("c1"), igc, msg("developer", "d"), fco("c1")]),
                vec!["User[q]", "Asst[tu c1]", "User[tr c1, img]"],
                Some("d"),
            ),
            // C: the image sits right after the results it followed.
            (
                json!([
                    q,
                    fc("c1"),
                    igc,
                    fco("c1"),
                    reasoning,
                    fc("c2"),
                    fco("c2"),
                    msg("assistant", "ok")
                ]),
                vec![
                    "User[q]",
                    "Asst[tu c1]",
                    "User[tr c1, img]",
                    "Asst[thinking, tu c2]",
                    "User[tr c2]",
                    "Asst[ok]",
                ],
                None,
            ),
            // D: after a user turn, before an assistant message.
            (
                json!([q, igc, msg("assistant", "x")]),
                vec!["User[q, img]", "Asst[x]"],
                None,
            ),
            // D: between parallel calls.
            (
                json!([fc("c1"), igc, fc("c2"), fco("c1"), fco("c2")]),
                vec!["Asst[tu c1, tu c2]", "User[tr c1, tr c2, img]"],
                None,
            ),
            // A developer message (no turn) between parallel outputs.
            (
                json!([
                    fc("c1"),
                    fc("c2"),
                    igc,
                    fco("c1"),
                    msg("developer", "d"),
                    fco("c2")
                ]),
                vec!["Asst[tu c1, tu c2]", "User[tr c1, tr c2, img]"],
                Some("d"),
            ),
            // Before a user message, and at the end.
            (
                json!([q, igc, {"role": "user", "content": "more"}]),
                vec!["User[q, img, more]"],
                None,
            ),
            (json!([q, igc]), vec!["User[q, img]"], None),
        ]) {
            let body = json!({"model": "m", "input": input});
            let req = parse_request(r, &body).unwrap();
            assert_eq!(turns(&req), want, "{body}");
            assert_eq!(req.system.as_deref(), system, "{body}");
        }
    }

    /// Chat tool definitions with no canonical form (a default-deny
    /// allow-list: only an object whose `type` is missing, null or
    /// `function` and whose `function` is an object with a string `name`
    /// has one), a `tool_choice` with none (only null, `auto`, `none`,
    /// `required`, and a function choice whose name the parser reads is a
    /// string, `{"type": "function", "function": {"name": <string>}}` or
    /// `{"type": "function", "name": <string>}`, have one), a `tools` that
    /// is neither an array nor null, the legacy `functions` (but `[]`) and
    /// `function_call` (but `auto` and `none`),
    /// and a `web_search_options` mark [`MediaShape::wire_tools`]: neither
    /// passthrough only nor state, but media. Before, the parse dropped
    /// them all, so a translation served the request without them.
    #[test]
    fn chat_uncanonical_tools_are_marked() {
        use crate::dialect::{
            MediaShape, is_uncanonical_chat_tool, is_uncanonical_chat_tool_choice, scan_media,
            tool_choice_from_openai,
        };
        let c = ApiDialect::OpenaiChat;
        let marked = |got: &MediaShape, at: &Value| {
            assert!(got.wire_tools, "{at}");
            assert!(!got.passthrough_only() && !got.state, "{at}");
            assert!(!got.responses_only() && !got.is_empty(), "{at}");
            assert!(!got.wire_items && got.kinds.media().is_empty(), "{at}");
        };
        let unmarked = |body: &Value| {
            let got = scan_media(c, body);
            assert!(!got.wire_tools && got.is_empty(), "{body}");
        };
        let msgs = json!([{"role": "user", "content": "q"}]);
        let func = json!({"type": "function", "function": {"name": "f", "description": "d",
            "strict": true, "parameters": {"type": "object"}}});
        // Deny: every entry but a named function.
        for tool in [
            json!({"type": "custom", "custom": {"name": "apply_patch",
                   "format": {"type": "text"}}}),
            json!({"type": "custom", "custom": {"name": "sql",
                   "format": {"type": "grammar", "grammar": {"syntax": "lark", "definition": "x"}}}}),
            // A typed entry the parser would read as a plain function.
            json!({"type": "custom", "function": {"name": "f"}}),
            json!({"type": "web_search"}),
            json!({"type": "future_tool_2027", "function": {"name": "f"}}),
            json!({"type": 7, "function": {"name": "f"}}),
            json!({"type": true, "function": {"name": "f"}}),
            json!("f"),
            json!(7),
            json!(null),
            json!([func]),
            json!({"type": "function"}),
            json!({"type": "function", "function": {}}),
            json!({"type": "function", "function": {"name": 7}}),
            json!({"type": "function", "function": {"name": null}}),
            json!({"type": "function", "function": "f"}),
            json!({"type": "function", "function": ["f"]}),
            // The Responses shape: its `name` is not under `function`.
            json!({"type": "function", "name": "f"}),
        ] {
            assert!(is_uncanonical_chat_tool(&tool), "{tool}");
            let body = json!({"model": "m", "messages": msgs, "tools": [func, tool]});
            marked(&scan_media(c, &body), &body);
        }
        // Allow: a named function with a `function`, missing or null type.
        let untyped = json!({"function": {"name": "g", "parameters": {"type": "object"}}});
        let null_typed = json!({"type": null, "function": {"name": "h"}});
        for tool in [&func, &untyped, &null_typed] {
            assert!(!is_uncanonical_chat_tool(tool), "{tool}");
        }
        // Function tools only, with each canonical choice: no mark.
        let tools = json!([func, untyped, null_typed]);
        for choice in [
            None,
            Some(json!(null)),
            Some(json!("auto")),
            Some(json!("none")),
            Some(json!("required")),
            Some(json!({"type": "function", "function": {"name": "f"}})),
            // The Responses shape, which the parser reads too, and both
            // (the parser reads `function.name` first).
            Some(json!({"type": "function", "name": "f"})),
            Some(json!({"type": "function", "function": {"name": "f"}, "name": "g"})),
        ] {
            let mut body = json!({"model": "m", "messages": msgs, "tools": tools});
            if let Some(ch) = &choice {
                assert!(!is_uncanonical_chat_tool_choice(ch), "{ch}");
                body["tool_choice"] = ch.clone();
                // Every function choice allowed is one the parser names.
                if ch.is_object() {
                    let want = json!({"type": "tool", "name": "f"});
                    assert_eq!(tool_choice_from_openai(ch), want, "{ch}");
                    let req = parse_request(c, &body).unwrap();
                    assert_eq!(req.tool_choice, Some(want), "{body}");
                }
            }
            unmarked(&body);
            // The parse keeps every one of them.
            assert_eq!(parse_request(c, &body).unwrap().tools.len(), 3, "{body}");
        }
        // `tools: []`, `tools: null`, a missing `tools`.
        unmarked(&json!({"model": "m", "messages": msgs, "tools": []}));
        unmarked(&json!({"model": "m", "messages": msgs, "tools": null}));
        unmarked(&json!({"model": "m", "messages": msgs}));
        // Deny: every other choice, whatever the tools.
        for choice in [
            json!({"type": "allowed_tools", "allowed_tools": {"mode": "auto",
                   "tools": [{"type": "function", "function": {"name": "f"}}]}}),
            json!({"type": "custom", "custom": {"name": "apply_patch"}}),
            json!({"type": "custom", "function": {"name": "f"}}),
            json!({"type": "function"}),
            json!({"type": "function", "function": {}}),
            json!({"type": "function", "function": {"name": 7}}),
            json!({"type": "function", "function": "f"}),
            // The name the parser reads first is not a string (it would
            // widen the choice to `auto`, never read `name`).
            json!({"type": "function", "function": {"name": 7}, "name": "f"}),
            json!({"type": "function", "name": 7}),
            // A type-less choice: not `{"type": "function"}`.
            json!({"function": {"name": "f"}}),
            json!({"name": "f"}),
            json!("x"),
            json!("any"),
            json!(7),
            json!(true),
            json!(["auto"]),
        ] {
            assert!(is_uncanonical_chat_tool_choice(&choice), "{choice}");
            let body = json!({"model": "m", "messages": msgs, "tools": [func],
                "tool_choice": choice});
            marked(&scan_media(c, &body), &body);
        }
        // A `tools` that is neither an array nor null: the parse reads
        // nothing of it.
        for tools in [func.clone(), json!("f"), json!(7), json!(true)] {
            let body = json!({"model": "m", "messages": msgs, "tools": tools});
            marked(&scan_media(c, &body), &body);
            assert!(parse_request(c, &body).unwrap().tools.is_empty(), "{body}");
        }
        // The legacy `functions` (unless null or `[]`), `function_call`
        // (unless null, `auto` or `none`) and the hosted web search's
        // `web_search_options` (unless null): the parse reads none of them.
        let legacy = json!({"name": "f", "parameters": {"type": "object"}});
        for (key, value) in [
            ("functions", json!([legacy])),
            ("functions", json!(legacy)),
            ("functions", json!("f")),
            ("function_call", json!({"name": "f"})),
            ("function_call", json!("required")),
            ("function_call", json!("x")),
            ("function_call", json!(7)),
            ("web_search_options", json!({})),
            ("web_search_options", json!({"search_context_size": "low"})),
            ("web_search_options", json!(true)),
        ] {
            let mut body = json!({"model": "m", "messages": msgs});
            body[key] = value;
            marked(&scan_media(c, &body), &body);
            assert!(parse_request(c, &body).unwrap().tools.is_empty(), "{body}");
        }
        for (key, value) in [
            ("functions", json!([])),
            ("functions", json!(null)),
            ("function_call", json!("auto")),
            ("function_call", json!("none")),
            ("function_call", json!(null)),
            ("web_search_options", json!(null)),
        ] {
            let mut body = json!({"model": "m", "messages": msgs, "tools": [func]});
            body[key] = value;
            unmarked(&body);
        }
        // Only a chat client: a Responses or an Anthropic body with the
        // same keys is not scanned by these rules.
        let resp = json!({"model": "m", "input": "q", "functions": [legacy],
            "web_search_options": {}, "function_call": {"name": "f"}});
        assert!(!scan_media(ApiDialect::OpenaiResponses, &resp).wire_tools);
        let anth = json!({"model": "m", "max_tokens": 8, "messages": msgs,
            "functions": [legacy], "web_search_options": {}});
        assert!(!scan_media(ApiDialect::AnthropicMessages, &anth).wire_tools);
    }

    /// A same-origin chat rebuild (an `inline_remote_images` chat API
    /// provider) sends the client's `tools` and `tool_choice` byte for
    /// byte (a `custom` tool, a function's `strict`, an `allowed_tools`
    /// choice), and its `functions`, `function_call` and
    /// `web_search_options` as sent; neither key when it sent none. The
    /// canonical parse is unchanged (named functions only), and a build
    /// for another wire gets the builder's function tools and mapped
    /// choice, nothing of the client's.
    #[test]
    fn a_chat_rebuild_sends_the_clients_tools_verbatim() {
        let c = ApiDialect::OpenaiChat;
        let tools = json!([
            {"type": "function", "function": {"name": "f", "strict": true,
             "parameters": {"type": "object", "properties": {}, "additionalProperties": false}}},
            {"type": "custom", "custom": {"name": "apply_patch", "description": "Apply a patch.",
             "format": {"type": "grammar", "grammar": {"syntax": "lark", "definition": "start: /.+/"}}}}
        ]);
        let choice = json!({"type": "allowed_tools", "allowed_tools": {"mode": "required",
            "tools": [{"type": "function", "function": {"name": "f"}},
                      {"type": "custom", "custom": {"name": "apply_patch"}}]}});
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}],
            "tools": tools, "tool_choice": choice, "web_search_options": {},
            "functions": [{"name": "g"}], "function_call": {"name": "g"}});
        let req = parse_request(c, &body).unwrap();
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "f");
        let v = build_request(c, &req, "up").unwrap();
        assert_eq!(v["tools"], tools, "{v}");
        assert_eq!(v["tool_choice"], choice, "{v}");
        for k in ["web_search_options", "functions", "function_call"] {
            assert_eq!(v[k], body[k], "{k}: {v}");
        }
        // A `tool_choice: null` is sent as null, never as the builder's
        // `auto`.
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}],
            "tools": tools, "tool_choice": null});
        let v = build_request(c, &parse_request(c, &body).unwrap(), "up").unwrap();
        assert_eq!(v["tool_choice"], json!(null), "{v}");
        // Neither key sent: neither built.
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}]});
        let v = build_request(c, &parse_request(c, &body).unwrap(), "up").unwrap();
        assert!(
            v.get("tools").is_none() && v.get("tool_choice").is_none(),
            "{v}"
        );
        // Another wire: the builder's function tool and mapped choice.
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "q"}],
            "tools": tools, "tool_choice": {"type": "function", "function": {"name": "f"}},
            "web_search_options": {}});
        let req = parse_request(c, &body).unwrap();
        let v = build_request(ApiDialect::OpenaiResponses, &req, "up").unwrap();
        assert_eq!(
            v["tools"],
            json!([{"type": "function", "name": "f", "description": null,
                "parameters": {"type": "object", "properties": {}, "additionalProperties": false}}]),
            "{v}"
        );
        assert_eq!(
            v["tool_choice"],
            json!({"type": "function", "name": "f"}),
            "{v}"
        );
        assert!(v.get("web_search_options").is_none(), "{v}");
        let v = build_request(ApiDialect::AnthropicMessages, &req, "up").unwrap();
        assert_eq!(v["tools"].as_array().map(Vec::len), Some(1), "{v}");
        assert_eq!(v["tools"][0]["name"], "f", "{v}");
        assert_eq!(
            v["tool_choice"],
            json!({"type": "tool", "name": "f"}),
            "{v}"
        );
        assert!(v.get("web_search_options").is_none(), "{v}");
    }
}
