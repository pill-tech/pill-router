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

use super::{BuildError, file_container_kind, file_kind, never_image, str_at};
use crate::canonical::{ContentPart, FileProvider, MediaKind, MediaSource, normalize_media_type};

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

/// The media kinds an ACP prompt can carry to a harness that advertised
/// `caps`; unknown caps (no harness initialized yet) allow every kind at
/// plan time, and the prompt-time build decides.
pub fn acp_kinds(caps: Option<PromptCaps>) -> ModalitySet {
    match caps {
        Some(c) => c.prompt_media(),
        None => ModalitySet::EMPTY
            .with(Modality::Pdf)
            .with(Modality::Audio)
            .with(Modality::Video)
            .with(Modality::File),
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
fn generic_type(media_type: &str) -> bool {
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

/// An OpenAI `input_audio` part (`{"input_audio": {"data", "format"}}`).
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

/// The inline source of a file container's `file_data` (a `data:` URL, or
/// bare base64 typed from the part's kind).
fn file_data_source(data: &str, kind: Modality) -> MediaSource {
    MediaSource::from_inline(data, default_type(MediaKind::of(kind)))
}

/// A Chat Completions media part (`input_audio`, `file`, `video_url`);
/// `None` for any other part.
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
        "input_audio" => Some(parse_input_audio(part)),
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
                (None, None, None) => MediaSource::Url { url: String::new() },
            };
            Some(media(kind, source, filename))
        }
        _ => None,
    }
}

/// An Anthropic `document` block. A `content`-source document (and any
/// source type this router does not know) has no canonical form: `None`,
/// and [`super::scan_media`] marks the request `opaque` (same-dialect
/// passthrough only). `citations` / `context` are output behaviour, not
/// input media: a translation leaves them out.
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

/// A Responses user content part.
pub(crate) fn responses_part(
    kind: MediaKind,
    source: &MediaSource,
    filename: Option<&str>,
) -> Result<Value, BuildError> {
    match (kind, source) {
        (MediaKind::Audio, MediaSource::Base64 { media_type, data }) => {
            let format = openai_audio_format(media_type).ok_or(unmapped(kind))?;
            Ok(json!({"type": "input_audio", "input_audio": {"data": data, "format": format}}))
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
        assert_eq!(
            got.file_ids,
            FileProviderSet::default().with(FileProvider::Anthropic)
        );
        assert!(!got.opaque);

        // Responses `prompt.variables`: substituted upstream, never parsed,
        // so their media are nested (passthrough only, file ids pinned),
        // and the template itself is noted.
        let templated = |vars: Value| {
            json!({"model": "m", "prompt": {"id": "pmpt_1", "version": "2", "variables": vars},
                   "input": [{"role": "user", "content": "q"}]})
        };
        let got = scan_media(R, &templated(json!({"doc": resp_file, "who": "Ada"})));
        assert_eq!(
            got,
            MediaShape {
                template: true,
                ..nested
            }
        );
        assert!(got.passthrough_only());
        let image = ModalitySet::of(&[Modality::Image]);
        let got = scan_media(
            R,
            &templated(json!({"pic": {"type": "input_image",
                "image_url": "data:image/png;base64,iVBORw0KGgo="}})),
        );
        assert_eq!((got.kinds, got.nested, got.template), (image, image, true));
        assert!(got.inline_bytes > 0);
        // By file id: pinned to its provider (an image is opaque too).
        let got = scan_media(
            R,
            &templated(
                json!({"doc": {"type": "input_file", "file_id": "file-v", "filename": "a.pdf"}}),
            ),
        );
        assert_eq!((got.file_ids, got.kinds, got.nested), (openai, pdf, pdf));
        let got = scan_media(
            R,
            &templated(json!({"pic": {"type": "input_image", "file_id": "file-i"}})),
        );
        assert!(got.opaque && got.template);
        assert_eq!(got.file_ids, openai);
        // Text-only variables and a bare template: no media, still a template.
        let got = scan_media(
            R,
            &templated(json!({"who": {"type": "input_text", "text": "Ada"}})),
        );
        assert_eq!(
            got,
            MediaShape {
                template: true,
                ..MediaShape::default()
            }
        );
        assert!(!got.is_empty());
        let got = scan_media(R, &json!({"model": "m", "prompt": {"id": "pmpt_1"}}));
        assert!(got.template && !got.is_empty());
        // A null `prompt`, or a `prompt` on another wire, is no template.
        assert!(!scan_media(R, &json!({"model": "m", "prompt": null, "input": "q"})).template);
        assert!(
            !scan_media(
                C,
                &json!({"model": "m", "prompt": {"id": "p"}, "messages": []})
            )
            .template
        );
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
            (R, Audio, b64("audio/wav", WAV), Some(WAV)),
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

    /// The client parts of `kind` from `source` (`b64`, `url` or `id`)
    /// each wire can express, carrying `needle` (the payload, URL or id).
    fn client_parts(kind: MediaKind, source: &str) -> Vec<(ApiDialect, Value, &'static str)> {
        let (mt, data) = match kind {
            MediaKind::Pdf => ("application/pdf", PDF),
            MediaKind::Audio => ("audio/wav", WAV),
            MediaKind::Video => ("video/mp4", MP4),
            MediaKind::File => ("application/zip", BLOB),
        };
        let url = match kind {
            MediaKind::Pdf => "https://x.test/m.pdf",
            MediaKind::Audio => "https://x.test/m.wav",
            MediaKind::Video => "https://x.test/m.mp4",
            MediaKind::File => "https://x.test/m.bin",
        };
        let du = format!("data:{mt};base64,{data}");
        let name = match kind {
            MediaKind::Pdf => "m.pdf",
            MediaKind::Audio => "m.wav",
            MediaKind::Video => "m.mp4",
            MediaKind::File => "m.bin",
        };
        let mut out = Vec::new();
        use ApiDialect::{AnthropicMessages as A, OpenaiChat as C, OpenaiResponses as R};
        match (kind, source) {
            (MediaKind::Audio, "b64") => {
                let a =
                    json!({"type": "input_audio", "input_audio": {"data": data, "format": "wav"}});
                out.push((C, a.clone(), data));
                out.push((R, a, data));
            }
            (MediaKind::Video, "b64") => out.push((
                C,
                json!({"type": "video_url", "video_url": {"url": du}}),
                data,
            )),
            (MediaKind::Video, "url") => out.push((
                C,
                json!({"type": "video_url", "video_url": {"url": url}}),
                url,
            )),
            (_, "b64") => {
                out.push((
                    C,
                    json!({"type": "file", "file": {"file_data": du, "filename": name}}),
                    data,
                ));
                out.push((
                    R,
                    json!({"type": "input_file", "file_data": du, "filename": name}),
                    data,
                ));
            }
            (_, "url") => {
                out.push((R, json!({"type": "input_file", "file_url": url}), url));
            }
            (_, "id") => {
                out.push((
                    C,
                    json!({"type": "file", "file": {"file_id": "file-x", "filename": name}}),
                    "file-x",
                ));
                out.push((
                    R,
                    json!({"type": "input_file", "file_id": "file-x", "filename": name}),
                    "file-x",
                ));
                out.push((
                    A,
                    json!({"type": "document", "source": {"type": "file", "file_id": "file_y"}}),
                    "file_y",
                ));
            }
            _ => {}
        }
        if source == "b64" {
            out.push((
                A,
                json!({"type": "document",
                "source": {"type": "base64", "media_type": mt, "data": data}}),
                data,
            ));
        }
        if (kind, source) == (MediaKind::Pdf, "url") {
            out.push((
                A,
                json!({"type": "document", "source": {"type": "url", "url": url}}),
                url,
            ));
        }
        out
    }

    /// Where a media part sits in a client body.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Place {
        User,
        System,
        Developer,
        Tool,
        Assistant,
    }

    impl Place {
        const ALL: [Place; 5] = [
            Place::User,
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

    /// A `client` body with `part` at `place` beside a user "q" (none when
    /// the wire has no such place: Anthropic has no developer role).
    fn client_body(client: ApiDialect, place: Place, part: Value) -> Option<Value> {
        let q = json!({"role": "user", "content": "q"});
        Some(match (client, place) {
            (_, Place::User) => match client {
                ApiDialect::OpenaiChat => chat(part),
                ApiDialect::OpenaiResponses => responses(part),
                _ => anthropic(part),
            },
            (ApiDialect::OpenaiChat, Place::System | Place::Developer) => {
                let role = if place == Place::System {
                    "system"
                } else {
                    "developer"
                };
                json!({"model": "m", "messages": [{"role": role, "content": [part]}, q]})
            }
            (ApiDialect::OpenaiChat, Place::Tool) => json!({"model": "m", "messages": [q,
                {"role": "assistant", "content": null, "tool_calls": [{"id": "t1",
                    "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "t1", "content": [part]}]}),
            (ApiDialect::OpenaiChat, Place::Assistant) => json!({"model": "m", "messages": [q,
                {"role": "assistant", "content": [part]}]}),
            (ApiDialect::OpenaiResponses, Place::System | Place::Developer) => {
                let role = if place == Place::System {
                    "system"
                } else {
                    "developer"
                };
                json!({"model": "m", "input": [{"role": role, "content": [part]}, q]})
            }
            (ApiDialect::OpenaiResponses, Place::Tool) => json!({"model": "m", "input": [q,
                {"type": "function_call", "call_id": "t1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "t1", "output": [part]}]}),
            (ApiDialect::OpenaiResponses, Place::Assistant) => json!({"model": "m", "input": [q,
                {"type": "message", "role": "assistant", "content": [part]}]}),
            (_, Place::System) => json!({"model": "m", "max_tokens": 10, "system": [part],
                "messages": [q]}),
            (_, Place::Tool) => json!({"model": "m", "max_tokens": 10, "messages": [q,
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [part]}]}]}),
            (_, Place::Assistant) => json!({"model": "m", "max_tokens": 10, "messages": [q,
                {"role": "assistant", "content": [part]}]}),
            (_, Place::Developer) => return None,
        })
    }

    /// One target per upstream wire (every kind verified, file ids opted
    /// in) and three ACP harnesses (no caps, every cap, audio only).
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
target = { kind = "api_provider_pool", providers = ["chat", "resp", "anth", "gem"] }
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity" }
"#;

    /// Never a silent drop, checked against the original body: for every
    /// client wire × place (user, system/developer, tool, assistant) ×
    /// upstream wire (and an ACP harness with and without caps) × kind ×
    /// source, a target the router plans ([`crate::media::can_carry`] on
    /// [`crate::dialect::scan_media`] of the body as sent) either gets a
    /// built body holding every media payload of that original body (after
    /// the router's prefetch where the cell says so), or the build skips it
    /// (`MediaUnmapped`). A target not planned is skipped too; same-dialect
    /// passthrough sends the body verbatim. No third outcome.
    #[test]
    fn never_a_silent_drop() {
        use crate::dialect::scan_media;
        use crate::media::{can_carry, passes_through};
        use base64::Engine as _;
        use pill_router_core::RouterConfig;
        use pill_router_core::modality::PromptCapsBoard;
        let cfg = RouterConfig::parse(PROPERTY_CFG).unwrap();
        let board = PromptCapsBoard::new();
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
        let targets: Vec<(&str, MediaWire)> = vec![
            ("api:chat", MediaWire::Api(ApiDialect::OpenaiChat)),
            ("api:resp", MediaWire::Api(ApiDialect::OpenaiResponses)),
            ("api:anth", MediaWire::Api(ApiDialect::AnthropicMessages)),
            ("api:gem", MediaWire::Api(ApiDialect::GeminiNative)),
            ("acct:ag-none", MediaWire::Acp(PromptCaps::default())),
            ("acct:ag-full", MediaWire::Acp(all_caps)),
            ("acct:ag-audio", MediaWire::Acp(audio_caps)),
        ];
        let fetched = b"%PDF-fetched-bytes";
        let fetched_b64 = base64::engine::general_purpose::STANDARD.encode(fetched);
        let (mut checked, mut mapped, mut unmapped, mut unplanned) = (0, 0, 0, 0);
        for kind in MediaKind::ALL {
            for source in ["b64", "url", "id"] {
                for (client, part, needle) in client_parts(kind, source) {
                    for place in Place::ALL {
                        let Some(body) = client_body(client, place, part.clone()) else {
                            continue;
                        };
                        // What the router plans on: the body as sent.
                        let shape = scan_media(client, &body);
                        assert!(
                            shape.kinds.contains(kind.modality())
                                || source == "id" && client == ApiDialect::AnthropicMessages,
                            "{client:?} {place:?} {kind:?} {source}: {shape:?}"
                        );
                        assert!(body.to_string().contains(needle));
                        for (key, wire) in &targets {
                            checked += 1;
                            let at = format!("{client:?} {place:?} → {key} {kind:?} {source}");
                            if passes_through(&cfg, client, key) {
                                continue; // the original body, verbatim
                            }
                            if !can_carry(&cfg, Some(&board), "m", client, key, &shape) {
                                unplanned += 1;
                                continue;
                            }
                            // Flattened content never reaches a translation.
                            assert!(!place.flattened(), "planned a translation: {at}");
                            let mut req = parse_request(client, &body).unwrap();
                            // The router's prefetch: a URL on a prefetch cell
                            // becomes the fetched bytes.
                            let mut needle = needle.to_string();
                            for (_, k, src) in req.media_mut() {
                                if matches!(src, MediaSource::Url { .. })
                                    && needs_prefetch(*wire, k)
                                {
                                    let media_type = match k {
                                        MediaKind::Pdf => "application/pdf",
                                        MediaKind::Audio => "audio/wav",
                                        MediaKind::Video => "video/mp4",
                                        MediaKind::File => "application/zip",
                                    };
                                    *src = b64(media_type, &fetched_b64);
                                    needle = fetched_b64.clone();
                                }
                            }
                            let built = match wire {
                                MediaWire::Api(d) => build_request(*d, &req, "m"),
                                MediaWire::Acp(c) => acp_prompt_for_test(&req, *c),
                            };
                            match built {
                                Ok(v) => {
                                    let text = v.to_string();
                                    assert!(text.contains(&needle), "dropped: {at}: {text}");
                                    assert!(text.contains('q'), "{at}");
                                    mapped += 1;
                                }
                                Err(BuildError::MediaUnmapped { kind: k }) => {
                                    // The kind of the part as parsed (an
                                    // Anthropic file-id document is a `file`).
                                    assert_eq!(k, first_media(&req).0, "{at}");
                                    // The precheck agrees with the build.
                                    assert!(precheck(*wire, &req).is_err(), "{at}");
                                    unmapped += 1;
                                }
                                Err(e) => panic!("{at}: {e:?}"),
                            }
                        }
                    }
                }
            }
        }
        assert!(
            checked > 600 && mapped > 50 && unmapped > 20 && unplanned > 100,
            "{checked} {mapped} {unmapped} {unplanned}"
        );

        // A Responses `prompt` template (text or media variables) travels
        // as an unknown field: every planned target gets it in its built
        // body (the Responses wire), or the build refuses
        // (`PromptTemplate`); a translation or a harness is never planned.
        let du = format!("data:application/pdf;base64,{PDF}");
        for vars in [
            json!({"who": "Ada"}),
            json!({"doc": {"type": "input_file", "file_data": du, "filename": "a.pdf"}}),
            json!({"pic": {"type": "input_image", "image_url": "https://x.test/a.png"}}),
        ] {
            let body = json!({"model": "m", "prompt": {"id": "pmpt_keep", "variables": vars},
                              "input": [{"role": "user", "content": "q"}]});
            let client = ApiDialect::OpenaiResponses;
            let shape = scan_media(client, &body);
            assert!(shape.template, "{body}");
            let req = parse_request(client, &body).unwrap();
            assert!(req.prompt_template());
            let mut kept = 0;
            for (key, wire) in &targets {
                let at = format!("prompt {vars} → {key}");
                let planned = can_carry(&cfg, Some(&board), "m", client, key, &shape);
                match wire {
                    MediaWire::Api(d) if *d == client => {
                        assert!(planned, "{at}");
                        let v = build_request(*d, &req, "m").unwrap();
                        assert_eq!(v["prompt"], body["prompt"], "{at}");
                        kept += 1;
                    }
                    MediaWire::Api(d) => {
                        assert!(!planned, "planned a translation: {at}");
                        assert_eq!(
                            build_request(*d, &req, "m"),
                            Err(BuildError::PromptTemplate),
                            "{at}"
                        );
                    }
                    MediaWire::Acp(_) => assert!(!planned, "planned a harness: {at}"),
                }
            }
            assert_eq!(kept, 1);
        }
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
}
