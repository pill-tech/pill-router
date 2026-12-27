//! Protocol-neutral request and stream model used for dialect translation.

use pill_router_core::ApiDialect;
use pill_router_core::catalog::mask_model_ids;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ImageSource {
    Url { url: String },
    Base64 { media_type: String, data: String },
}

impl ImageSource {
    /// Base64 `data:` URLs decode into an inline source without any fetch.
    /// The scheme and `;base64` marker match in any case; the media type keeps
    /// only its `type/subtype`, lowercased (`image/jpg` read as `image/jpeg`),
    /// dropping parameters such as `;name=` or `;charset=`. With no media type,
    /// the type is read from the bytes (see [`sniff_image_type`]); bytes that
    /// are none of these leave the data URL as a URL, which
    /// [`CanonicalRequest::check_image_urls`] refuses. A data URL that is not
    /// base64 stays a URL too.
    pub fn from_url(url: &str) -> ImageSource {
        if let Some((meta, data)) = split_data_url(url) {
            let mut params = meta.split(';');
            let media_type = params.next().unwrap_or_default();
            if params.any(|p| p.trim().eq_ignore_ascii_case("base64")) {
                let data = data.trim();
                let media_type = if media_type.trim().is_empty() {
                    sniff_base64(data).map(str::to_string)
                } else {
                    Some(normalize_media_type(media_type))
                };
                if let Some(media_type) = media_type {
                    return ImageSource::Base64 {
                        media_type,
                        data: data.to_string(),
                    };
                }
            }
        }
        ImageSource::Url {
            url: url.to_string(),
        }
    }

    pub fn as_data_url(&self) -> String {
        match self {
            ImageSource::Url { url } => url.clone(),
            ImageSource::Base64 { media_type, data } => format!("data:{media_type};base64,{data}"),
        }
    }
}

/// Whether `url`, trimmed, has the `data:` scheme (in any case).
fn is_data_url(url: &str) -> bool {
    url.trim()
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
}

/// `(meta, data)` of a `data:` URL (scheme in any case), split at the first
/// comma.
pub(crate) fn split_data_url(url: &str) -> Option<(&str, &str)> {
    let url = url.trim();
    if !is_data_url(url) {
        return None;
    }
    url[5..].split_once(',')
}

/// `(media type, base64 payload)` of a base64 `data:` URL, the type as sent
/// (blank with none given). `None` for any other URL.
pub(crate) fn split_base64_url(url: &str) -> Option<(&str, &str)> {
    let (meta, data) = split_data_url(url)?;
    let mut params = meta.split(';');
    let media_type = params.next().unwrap_or_default();
    params
        .any(|p| p.trim().eq_ignore_ascii_case("base64"))
        .then(|| (media_type, data.trim()))
}

/// `(media type, base64 payload)` of a base64 `data:` URL, the type
/// normalized or, with none given, read from the bytes
/// ([`sniff_media_type`]). `None` for any other URL, a `data:` URL that is
/// not base64 or one of no known type.
pub(crate) fn base64_data_url(url: &str) -> Option<(String, &str)> {
    let (media_type, data) = split_base64_url(url)?;
    let media_type = if media_type.trim().is_empty() {
        sniff_base64_media(data)?.to_string()
    } else {
        normalize_media_type(media_type)
    };
    Some((media_type, data))
}

/// `type/subtype` of a media type, lowercased, with `image/jpg` (a common
/// misspelling no upstream accepts) read as `image/jpeg`.
pub(crate) fn normalize_media_type(media_type: &str) -> String {
    let m = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if m == "image/jpg" {
        "image/jpeg".into()
    } else {
        m
    }
}

/// The image type that `bytes` start with: PNG, JPEG, GIF, WebP, or an
/// ISO-BMFF image (AVIF, HEIC or HEIF) by its `ftyp` brand. Every type is
/// decided by the first 12 bytes.
pub fn sniff_image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        sniff_ftyp(bytes)
    } else {
        None
    }
}

/// The image type of an ISO-BMFF `ftyp` box: its major brand, or for the
/// generic HEIF brands (`mif1`, `msf1`) the first image brand among the
/// compatible ones that `bytes` hold. Video and other brands are not images.
fn sniff_ftyp(bytes: &[u8]) -> Option<&'static str> {
    let brand = |b: &[u8]| match b {
        b"avif" | b"avis" => Some("image/avif"),
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" => Some("image/heic"),
        _ => None,
    };
    let major = &bytes[8..12];
    if let Some(t) = brand(major) {
        return Some(t);
    }
    if major != b"mif1" && major != b"msf1" {
        return None;
    }
    // Compatible brands follow the major brand and the minor version, up to
    // the box's end.
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = size.min(bytes.len());
    let (compatible, _) = bytes.get(16..end).unwrap_or_default().as_chunks::<4>();
    compatible
        .iter()
        .find_map(|b| brand(b))
        .or(Some("image/heif"))
}

/// The image type of base64 `data`, read from its first bytes.
pub(crate) fn sniff_base64(data: &str) -> Option<&'static str> {
    use base64::Engine;
    // 16 base64 characters decode to the 12 bytes the sniffer needs.
    let head: String = data
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(16)
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(head.trim_end_matches('='))
        .ok()?;
    sniff_image_type(&bytes)
}

/// The kind of a non-image media part (1:1 with [`Modality`] minus text and
/// image).
///
/// [`Modality`]: pill_router_core::Modality
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Pdf,
    Audio,
    Video,
    /// A file of no more specific kind (an unknown or generic type).
    File,
}

impl MediaKind {
    pub const ALL: [MediaKind; 4] = [
        MediaKind::Pdf,
        MediaKind::Audio,
        MediaKind::Video,
        MediaKind::File,
    ];

    pub fn modality(self) -> pill_router_core::Modality {
        use pill_router_core::Modality;
        match self {
            MediaKind::Pdf => Modality::Pdf,
            MediaKind::Audio => Modality::Audio,
            MediaKind::Video => Modality::Video,
            MediaKind::File => Modality::File,
        }
    }

    /// The media kind of a modality; an image (never a media part: it has
    /// its own [`ContentPart::Image`]) or text counts as a plain file.
    pub fn of(m: pill_router_core::Modality) -> MediaKind {
        use pill_router_core::Modality;
        match m {
            Modality::Pdf => MediaKind::Pdf,
            Modality::Audio => MediaKind::Audio,
            Modality::Video => MediaKind::Video,
            Modality::Text | Modality::Image | Modality::File => MediaKind::File,
        }
    }

    pub fn as_str(self) -> &'static str {
        self.modality().as_str()
    }
}

/// The provider that issued a file id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileProvider {
    Openai,
    Anthropic,
    Gemini,
}

impl FileProvider {
    const fn bit(self) -> u8 {
        1 << (self as u8)
    }

    /// The provider whose file ids an upstream of dialect `d` takes.
    pub fn of_dialect(d: ApiDialect) -> FileProvider {
        match d {
            ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses => FileProvider::Openai,
            ApiDialect::AnthropicMessages => FileProvider::Anthropic,
            ApiDialect::GeminiNative => FileProvider::Gemini,
        }
    }
}

/// A set of [`FileProvider`]s (the providers whose file ids a request holds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FileProviderSet(u8);

impl FileProviderSet {
    pub const EMPTY: FileProviderSet = FileProviderSet(0);

    pub fn insert(&mut self, p: FileProvider) {
        self.0 |= p.bit();
    }

    #[must_use]
    pub fn with(mut self, p: FileProvider) -> Self {
        self.insert(p);
        self
    }

    pub fn contains(&self, p: FileProvider) -> bool {
        self.0 & p.bit() != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    /// Whether every provider in the set is `p` (true when empty).
    pub fn only(&self, p: FileProvider) -> bool {
        self.0 & !p.bit() == 0
    }
}

/// Where a media part's bytes are.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum MediaSource {
    /// Inline bytes; `media_type` is normalized ([`normalize_media_type`]).
    Base64 { media_type: String, data: String },
    /// A remote URL (never a `data:` URL that decoded).
    Url { url: String },
    /// An upload on one provider's Files API, by id.
    ProviderFile { provider: FileProvider, id: String },
}

/// Redacted: never the bytes, a URL's path or query, or a signature in it.
impl std::fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaSource::Base64 { media_type, data } => f
                .debug_struct("Base64")
                .field("media_type", media_type)
                .field("bytes", &base64_decoded_len(data))
                .finish(),
            MediaSource::Url { url } => f
                .debug_struct("Url")
                .field("origin", &redacted_origin(url))
                .finish(),
            MediaSource::ProviderFile { provider, id } => f
                .debug_struct("ProviderFile")
                .field("provider", provider)
                .field("id", id)
                .finish(),
        }
    }
}

/// `scheme://host` of `url` (no user info, path, query or fragment), or
/// just the scheme when it has no host.
pub(crate) fn redacted_origin(url: &str) -> String {
    match url::Url::parse(url.trim()) {
        Ok(u) => match u.host_str() {
            Some(h) => format!("{}://{h}", u.scheme()),
            None => format!("{}:", u.scheme()),
        },
        Err(_) => "<invalid>".into(),
    }
}

/// Decoded size of base64 text (whitespace and padding ignored).
pub(crate) fn base64_decoded_len(s: &str) -> u64 {
    let n = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .count() as u64;
    n * 3 / 4
}

impl MediaSource {
    /// A media URL as a source: a base64 `data:` URL decodes inline (its
    /// media type normalized; with none, read from the bytes by
    /// [`sniff_media_type`]), anything else stays a URL. A `data:` URL that
    /// is not base64, or of no type at all, stays a URL too, which
    /// [`CanonicalRequest::check_media_urls`] refuses.
    pub fn from_url(url: &str) -> MediaSource {
        match base64_data_url(url) {
            Some((media_type, data)) => MediaSource::Base64 {
                media_type,
                data: data.to_string(),
            },
            None => MediaSource::Url {
                url: url.to_string(),
            },
        }
    }

    /// Inline bytes given as a `data:` URL or as bare base64 (with
    /// `fallback_type` as the media type when it has none of its own).
    pub fn from_inline(data: &str, fallback_type: &str) -> MediaSource {
        if is_data_url(data) {
            return MediaSource::from_url(data);
        }
        MediaSource::Base64 {
            media_type: normalize_media_type(fallback_type),
            data: data.trim().to_string(),
        }
    }
}

/// How many leading bytes [`sniff_media_type`] reads (a PDF header may sit
/// anywhere in them; every other type is decided by the first 64).
pub const MEDIA_SNIFF_LEN: usize = 1024;

/// The type `bytes` start with: an image ([`sniff_image_type`], checked
/// first, so a JPEG's `FF D8` never reads as an MPEG audio frame), else a
/// PDF, audio or video container.
pub fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    sniff_image_type(bytes).or_else(|| sniff_av(bytes))
}

/// PDF, audio and video signatures (see [`sniff_media_type`]).
fn sniff_av(bytes: &[u8]) -> Option<&'static str> {
    let at = |i: usize, sig: &[u8]| bytes.get(i..i + sig.len()) == Some(sig);
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some("audio/wav");
    }
    if at(0, b"RIFF") && at(8, b"AVI ") {
        return Some("video/x-msvideo");
    }
    if at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        return Some("audio/aiff");
    }
    if at(0, b"ID3") {
        return Some("audio/mpeg");
    }
    if at(0, b"fLaC") {
        return Some("audio/flac");
    }
    if at(0, b"OggS") {
        return Some("audio/ogg");
    }
    if at(0, &[0x1a, 0x45, 0xdf, 0xa3]) {
        let head = &bytes[..bytes.len().min(64)];
        let matroska = head.windows(8).any(|w| w == b"matroska");
        return Some(if matroska {
            "video/x-matroska"
        } else {
            "video/webm"
        });
    }
    if at(0, &[0x00, 0x00, 0x01, 0xba]) {
        return Some("video/mpeg");
    }
    if at(4, b"ftyp") && bytes.len() >= 12 {
        let brand = &bytes[8..12];
        return match brand {
            b"M4A " | b"M4B " => Some("audio/mp4"),
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"dash" | b"M4V " => {
                Some("video/mp4")
            }
            b"qt  " => Some("video/quicktime"),
            _ if brand.starts_with(b"3gp") => Some("video/3gpp"),
            _ if brand.starts_with(b"3g2") => Some("video/3gpp2"),
            _ => None,
        };
    }
    if let [0xff, b1, ..] = bytes {
        // ADTS AAC: sync, layer 00 (`FF F1` MPEG-4, `FF F9` MPEG-2).
        if b1 & 0xf6 == 0xf0 {
            return Some("audio/aac");
        }
        // MPEG audio frame sync: 11 set bits, a version that is not
        // reserved (01) and a layer that is not reserved (00).
        if b1 & 0xe0 == 0xe0 && (b1 >> 3) & 0b11 != 0b01 && (b1 >> 1) & 0b11 != 0 {
            return Some("audio/mpeg");
        }
    }
    let head = &bytes[..bytes.len().min(MEDIA_SNIFF_LEN)];
    if head.windows(5).any(|w| w == b"%PDF-") {
        return Some("application/pdf");
    }
    None
}

/// The type of base64 `data`, read from its first bytes
/// ([`sniff_media_type`]).
pub(crate) fn sniff_base64_media(data: &str) -> Option<&'static str> {
    use base64::Engine;
    // 1368 base64 characters decode to the 1026 bytes the sniffer reads.
    let head: String = data
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(1368)
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(head.trim_end_matches('='))
        .ok()?;
    sniff_media_type(&bytes)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    /// A PDF, audio, video or other file part.
    Media {
        kind: MediaKind,
        source: MediaSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        /// Producer signature bound to this call (Gemini `thoughtSignature`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonMessage {
    pub role: Role,
    pub content: Vec<ContentPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

/// A request in neutral form.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CanonicalRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<CanonMessage>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub stream: bool,
    pub tools: Vec<CanonTool>,
    pub tool_choice: Option<Value>,
    /// Whether the model may call several tools in one turn, as the client
    /// asked: chat and Responses `parallel_tool_calls` (a boolean only), or
    /// Anthropic `tool_choice.disable_parallel_tool_use` (`true` is
    /// `Some(false)`). `None` when the client said nothing. Builders write
    /// only `Some(false)` (at most one call per turn), and only when the
    /// built request has a tool: several calls are already every wire's
    /// default. This field is the single source a build reads, never a
    /// `disable_parallel_tool_use` left inside `tool_choice`.
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    /// Reasoning/thinking configuration in the client's original shape.
    pub thinking: Option<Value>,
    /// Unknown top-level fields, forwarded only to the same dialect they came from.
    pub extra: Map<String, Value>,
    /// Dialect the client spoke (decides where `extra` and signatures may go).
    pub origin: Option<ApiDialect>,
}

impl CanonicalRequest {
    /// Whether a build writes the one-call-per-turn setting: the client
    /// asked for it ([`Self::parallel_tool_calls`] is `Some(false)`) and the
    /// request has a tool to call. Chat, Responses and Anthropic refuse the
    /// setting on a request with no tools.
    pub fn one_call_per_turn(&self) -> bool {
        self.parallel_tool_calls == Some(false) && !self.tools.is_empty()
    }

    /// Concatenated user-visible text, used when a target only takes a prompt.
    pub fn prompt_text(&self) -> String {
        let mut out = String::new();
        if let Some(s) = &self.system {
            out.push_str(s);
            out.push_str("\n\n");
        }
        for m in &self.messages {
            for p in &m.content {
                if let ContentPart::Text { text } = p {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
        out
    }

    /// Refuse any image `data:` URL the parsers could not inline: one with
    /// no comma (so no payload), one that is not base64, or base64 with no
    /// media type and bytes of no known image type. Sent on, it would reach
    /// the upstream with no usable type, or as a "URL" no upstream can fetch.
    pub fn check_image_urls(&self) -> Result<(), String> {
        for m in &self.messages {
            for p in &m.content {
                let ContentPart::Image {
                    source: ImageSource::Url { url },
                } = p
                else {
                    continue;
                };
                if !is_data_url(url) {
                    continue;
                }
                let Some((meta, _)) = split_data_url(url) else {
                    return Err("image data URL has no data".into());
                };
                return Err(
                    if meta
                        .split(';')
                        .skip(1)
                        .any(|p| p.trim().eq_ignore_ascii_case("base64"))
                    {
                        "image data URL has no media type, and its bytes are of no known image type"
                            .into()
                    } else {
                        "image data URL is not base64".into()
                    },
                );
            }
        }
        Ok(())
    }

    /// Refuse any media URL the parsers could not inline: a `data:` URL
    /// that is not base64 or whose bytes are of no known type, or an empty
    /// URL. Sent on, it would reach the upstream as a "URL" no upstream can
    /// fetch.
    pub fn check_media_urls(&self) -> Result<(), String> {
        for m in &self.messages {
            for p in &m.content {
                let ContentPart::Media {
                    source: MediaSource::Url { url },
                    ..
                } = p
                else {
                    continue;
                };
                if url.trim().is_empty() {
                    return Err("media URL is empty".into());
                }
                if is_data_url(url) {
                    return Err(match split_data_url(url) {
                        None => "media data URL has no data".into(),
                        Some((meta, _))
                            if meta
                                .split(';')
                                .skip(1)
                                .any(|p| p.trim().eq_ignore_ascii_case("base64")) =>
                        {
                            "media data URL has no media type, and its bytes are of no known type"
                                .into()
                        }
                        Some(_) => "media data URL is not base64".into(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Every media part, with its `(message, part)` index (stable for one
    /// parse of a request, so a prefetch can be reused across attempts).
    pub fn media_mut(
        &mut self,
    ) -> impl Iterator<Item = ((usize, usize), MediaKind, &mut MediaSource)> {
        self.messages.iter_mut().enumerate().flat_map(|(mi, m)| {
            m.content
                .iter_mut()
                .enumerate()
                .filter_map(move |(pi, p)| match p {
                    ContentPart::Media { kind, source, .. } => Some(((mi, pi), *kind, source)),
                    _ => None,
                })
        })
    }

    /// Every image part, with its `(message, part)` index.
    pub fn indexed_images_mut(
        &mut self,
    ) -> impl Iterator<Item = ((usize, usize), &mut ImageSource)> {
        self.messages.iter_mut().enumerate().flat_map(|(mi, m)| {
            m.content
                .iter_mut()
                .enumerate()
                .filter_map(move |(pi, p)| match p {
                    ContentPart::Image { source } => Some(((mi, pi), source)),
                    _ => None,
                })
        })
    }

    /// Mutable iterator over every image part.
    pub fn images_mut(&mut self) -> impl Iterator<Item = &mut ImageSource> {
        self.messages.iter_mut().flat_map(|m| {
            m.content.iter_mut().filter_map(|p| match p {
                ContentPart::Image { source } => Some(source),
                _ => None,
            })
        })
    }
}

/// Token usage. `input_tokens` excludes cache reads/writes in every dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    /// All cache writes, whatever their TTL; never below the TTL split's sum.
    pub cache_write_tokens: u64,
    /// Anthropic `cache_creation.ephemeral_5m_input_tokens`, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_5m_tokens: Option<u64>,
    /// Anthropic `cache_creation.ephemeral_1h_input_tokens`, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
}

impl Usage {
    /// Merge a (possibly partial, cumulative) report: field-wise max. A TTL
    /// split reported by either side is kept (`None` orders below `Some`).
    pub fn merge(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.max(other.reasoning_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.max(other.cache_write_tokens);
        self.cache_write_5m_tokens = self.cache_write_5m_tokens.max(other.cache_write_5m_tokens);
        self.cache_write_1h_tokens = self.cache_write_1h_tokens.max(other.cache_write_1h_tokens);
        self.cache_write_tokens = self.cache_write_tokens.max(self.cache_write_split_total());
    }

    /// Whether the upstream reported a cache-write TTL split.
    pub fn has_cache_write_split(&self) -> bool {
        self.cache_write_5m_tokens.is_some() || self.cache_write_1h_tokens.is_some()
    }

    /// `5m + 1h` cache writes (0 when no split was reported).
    pub fn cache_write_split_total(&self) -> u64 {
        self.cache_write_5m_tokens
            .unwrap_or(0)
            .saturating_add(self.cache_write_1h_tokens.unwrap_or(0))
    }
}

/// How an upstream failure should be treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The client left the reply unread for so long that it was cut short.
    /// No verdict on the target: never a lock, a strike, an error row, a
    /// success or a failover.
    CallerStalled,
    /// Overload / capacity / brief rate limit. Retry elsewhere, lock briefly.
    Transient,
    /// Quota exhausted. Lock hard and fail over.
    QuotaExhausted,
    /// Credentials rejected.
    Auth,
    /// The request itself is bad; failing over will not help.
    Invalid,
    /// Anything else.
    Other,
    /// The upstream account has credit left, but not enough to reserve this
    /// request (a smaller request on the same model would still be served).
    CreditReservation,
    /// The upstream account has no usable credit left.
    CreditExhausted,
}

/// Neutral stream event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum StreamEvent {
    MessageStart {
        id: Option<String>,
        model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    SignatureDelta {
        signature: String,
    },
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallDelta {
        id: String,
        arguments: String,
    },
    ImageOutput {
        media_type: String,
        data: String,
    },
    Usage {
        usage: Usage,
    },
    Stop {
        reason: String,
    },
    Error {
        kind: ErrorKind,
        message: String,
    },
    /// A finished Responses output item with no neutral equivalent
    /// (`custom_tool_call`, `local_shell_call`, `web_search_call`, `mcp_call`,
    /// ...), carried verbatim. A Responses client gets it back as is; other
    /// dialects have no slot for it and drop it.
    RawItem {
        item: Value,
    },
    /// Refusal text from the model (a Responses `refusal` content part).
    RefusalDelta {
        text: String,
    },
    /// An early sign of real upstream output whose content arrives later or
    /// has no neutral form (an opaque item being added, custom tool input
    /// deltas, encrypted-only reasoning, ...). It counts as progress in every
    /// mode, passthrough and translate alike, so the pre-commit peek commits
    /// the stream. Writers and `Assembled::push` drop it.
    Progress,
    /// The model is working but has produced no output yet (a Claude 5.x
    /// empty `thinking_delta` into an open thinking block, about once a
    /// second during a silent think). Progress for commit, stall and deadline
    /// purposes, exactly like [`StreamEvent::Progress`], and written the same
    /// way; but not output, so it never sets a time to first output.
    Keepalive,
}

impl StreamEvent {
    /// Upstream progress: commits a stream to the client. Real output (see
    /// [`StreamEvent::is_output`]) or a [`StreamEvent::Keepalive`] (the model
    /// working, nothing to show yet).
    ///
    /// A policy refusal (`Stop { reason: "refusal" }`) is a final answer even
    /// with no content: it commits, so it reaches the client as is instead of
    /// being taken for an empty completion and retried on another target.
    ///
    /// A thinking signature alone is not progress: Gemini can end an empty
    /// reply with a signed empty part. A decoder whose signature is real
    /// output (Anthropic omitted thinking) emits [`StreamEvent::Progress`].
    pub fn is_progress(&self) -> bool {
        match self {
            StreamEvent::Stop { reason } => reason == "refusal",
            StreamEvent::TextDelta { text } => !text.is_empty(),
            StreamEvent::ThinkingDelta { text } => !text.is_empty(),
            StreamEvent::RefusalDelta { text } => !text.is_empty(),
            StreamEvent::ToolCallStart { .. }
            | StreamEvent::ToolCallDelta { .. }
            | StreamEvent::ImageOutput { .. }
            | StreamEvent::RawItem { .. }
            | StreamEvent::Progress
            | StreamEvent::Keepalive => true,
            _ => false,
        }
    }

    /// The first real output of a reply: progress that is not a mere
    /// [`StreamEvent::Keepalive`]. Non-empty thinking text counts (it is
    /// client-visible output); empty deltas, usage and keepalives never do.
    /// It sets the time to first output (ttft) used for latency routing.
    pub fn is_output(&self) -> bool {
        self.is_progress() && !matches!(self, StreamEvent::Keepalive)
    }
}

/// Short-window (per-minute / burst) rate limiting: transient, never a hard lock.
fn is_short_window_rate_limit(s: &str) -> bool {
    [
        "per minute",
        "per_minute",
        "per min",
        "perminute",
        "tokens per min",
        "requests per min",
        "(tpm)",
        "(rpm)",
        " tpm",
        " rpm",
        "tpm:",
        "rpm:",
        "too many requests",
        "rate_limit",
        "rate limit",
        "ratelimit",
        "requests_per_minute",
        "tokens_per_minute",
        "slow down",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Explicit account/billing exhaustion markers: always a hard quota error.
fn is_explicit_quota_exhaustion(s: &str) -> bool {
    [
        "insufficient_quota",
        "usage_limit_reached",
        "usage_limit",
        "usage limit",
        "exceeded your current quota",
        "billing",
        "credit balance",
        "per day",
        "per_day",
        "perday",
        "daily limit",
        "weekly limit",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Fields of a JSON credit error that hold the remaining credit (or the
/// tokens it still affords).
const CREDIT_JSON_FIELDS: [&str; 6] = [
    "available",
    "available_credits",
    "available_micro_usdc",
    "available_balance",
    "affordable_tokens",
    "remaining_credits",
];

/// Words that tie a credit error to the size of this one request.
const RESERVATION_SIGNALS: [&str; 9] = [
    "reservation",
    "requires",
    "required",
    "needed",
    "this request",
    "max_tokens",
    "input bound",
    "output bound",
    "exceeds",
];

/// Advice to ask for less, which only makes sense while credit remains.
const MAX_TOKENS_GUIDANCE: [&str; 4] = [
    "fewer max_tokens",
    "reduce max_tokens",
    "lower max_tokens",
    "fewer tokens",
];

/// Phrases that say outright that no credit is left.
const ZERO_CREDIT_PHRASES: [&str; 4] =
    ["0 credits", "zero credits", "no credits", "out of credits"];

/// Upstream error codes (a stream error's kind, or a JSON body's
/// `error.type`, `error.code`, `type` or `code`) that mark a credit error.
/// Matched exactly, never as substrings of a message, so a client cannot
/// trigger them by naming a field or choosing a value.
const CREDIT_ERROR_CODES: [&str; 7] = [
    "insufficient_credit",
    "insufficient_credits",
    "insufficient_balance",
    "credit_balance_too_low",
    "out_of_credits",
    "billing_error",
    "payment_required",
];

/// Validation codes: an error carrying one is never a credit error, whatever
/// its message echoes back.
const NON_CREDIT_CODES: [&str; 3] = [
    "invalid_value",
    "invalid_type",
    "missing_required_parameter",
];

/// Billing sentences an upstream opens its error message with for an empty
/// or short balance. Only matched at the start of the message.
const CREDIT_SENTENCES: [&str; 13] = [
    "your credit balance is too low",
    "credit balance is too low",
    "out of credits",
    "not enough credits",
    "insufficient usdc credit",
    "insufficient credit",
    "insufficient balance",
    "you have insufficient credit",
    "you have insufficient balance",
    "your account has insufficient",
    "account has insufficient",
    "exceeded your current credit",
    "this request requires more credits",
];

/// Wording of a validation error, which echoes client-chosen field names or
/// values and so is never read as a credit error.
const VALIDATION_FRAMING: [&str; 8] = [
    "extra inputs",
    "unrecognized request argument",
    "unknown field",
    "invalid parameter",
    "unexpected keyword",
    "invalid value",
    "input tag",
    "does not match",
];

/// Upstream error codes for a content-policy refusal: the upstream declined
/// the request itself, so every account and every retry gets the same
/// answer. Matched only as the error's own code (a decoder's `kind_hint`),
/// never in message text, so a client cannot choose the words that make a
/// failure read as one.
///
/// - `cyber_policy`: OpenAI Responses (ChatGPT Codex backend), in stream as
///   `response.failed` with `response.error = {"code": "cyber_policy",
///   "message": "This content was flagged for possible cybersecurity risk.
///   ..."}` and no HTTP status.
const CONTENT_POLICY_CODES: [&str; 1] = ["cyber_policy"];

/// Whether `kind_hint` (an upstream error's own code or type) names a
/// content-policy refusal ([`CONTENT_POLICY_CODES`]).
pub(crate) fn is_content_policy_refusal(kind_hint: &str) -> bool {
    let hint = kind_hint.trim();
    CONTENT_POLICY_CODES
        .iter()
        .any(|c| hint.eq_ignore_ascii_case(c))
}

/// Whether an error is a validation error (a validation code, or validation
/// wording in lowercased `s`), which echoes client input.
fn is_validation_error(kind_hint: &str, s: &str) -> bool {
    NON_CREDIT_CODES.contains(&kind_hint.trim().to_ascii_lowercase().as_str())
        || VALIDATION_FRAMING.iter().any(|v| s.contains(v))
}

/// Whether an error message is itself a billing sentence: it starts with
/// one (after an optional `error:` prefix) and has no validation wording.
/// A sentence in the middle of a message, such as a quoted echo of a client
/// value, never counts.
pub(crate) fn is_billing_sentence(message: &str) -> bool {
    let lower = message.trim().to_lowercase();
    let lead = lower
        .strip_prefix("error:")
        .map_or(lower.as_str(), str::trim_start);
    !VALIDATION_FRAMING.iter().any(|v| lower.contains(v))
        && CREDIT_SENTENCES.iter().any(|p| lead.starts_with(p))
}

/// Whether an upstream error is explicitly about prepaid credit, from what
/// the upstream itself says: an exact credit code (`kind_hint`, or the codes
/// of a JSON `body`), else a billing sentence that opens the error message.
/// A validation code always wins, so echoed client input never counts.
pub(crate) fn is_explicit_credit_error(kind_hint: &str, body: &str) -> bool {
    let mut codes = vec![kind_hint.trim().to_ascii_lowercase()];
    if let Ok(v) = serde_json::from_str::<Value>(body.trim())
        && v.is_object()
    {
        codes.extend(
            [
                v.pointer("/error/type"),
                v.pointer("/error/code"),
                v.get("type"),
                v.get("code"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|c| c.trim().to_ascii_lowercase()),
        );
    }
    if codes.iter().any(|c| NON_CREDIT_CODES.contains(&c.as_str())) {
        return false;
    }
    codes
        .iter()
        .any(|c| CREDIT_ERROR_CODES.contains(&c.as_str()))
        || is_billing_sentence(&extract_error_message(body))
}

fn has_reservation_signal(lower: &str) -> bool {
    RESERVATION_SIGNALS.iter().any(|k| lower.contains(k))
}

fn json_credit_number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite())
}

/// Structured credit fields of a JSON error body (top level or its `error`
/// object), if it has any that decide the case.
fn classify_credit_json(v: &Value, lower: &str) -> Option<ErrorKind> {
    let top = v.as_object()?;
    let mut found: Vec<(&str, f64)> = Vec::new();
    for o in std::iter::once(top).chain(top.get("error").and_then(Value::as_object)) {
        for f in CREDIT_JSON_FIELDS {
            if let Some(n) = o.get(f).and_then(json_credit_number) {
                found.push((f, n));
            }
        }
    }
    if found.is_empty() {
        return None;
    }
    if found.iter().any(|(_, n)| *n <= 0.0) {
        return Some(ErrorKind::CreditExhausted);
    }
    let affordable = found
        .iter()
        .any(|(f, n)| *f == "affordable_tokens" && *n > 0.0);
    let remaining = found
        .iter()
        .any(|(f, n)| *f != "affordable_tokens" && *n > 0.0);
    if affordable || (remaining && has_reservation_signal(lower)) {
        return Some(ErrorKind::CreditReservation);
    }
    None
}

/// Leading number of `s` (digits, `.` decimals, `,` thousands separators),
/// with an optional leading `-` sign, also before a currency sign
/// (`-2500`, `-$3.20`, `- $3.20`).
fn leading_number(s: &str) -> Option<f64> {
    if let Some(rest) = s.strip_prefix('-') {
        let rest = rest.trim_start_matches(|c: char| c == '$' || c.is_whitespace());
        return unsigned_number(rest).map(|n| -n);
    }
    unsigned_number(s)
}

fn unsigned_number(s: &str) -> Option<f64> {
    let raw: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .filter(|c| *c != ',')
        .collect();
    let raw = raw.trim_end_matches('.');
    if raw.is_empty() {
        return None;
    }
    raw.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn skip_separators(s: &str) -> &str {
    s.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '=' | '$' | ',' | '"' | '\'')
    })
}

/// Words that may sit between a credit key and its number
/// (`available credits: 0`, `balance is 0`). Any other word ends the search,
/// so `balance: requires $2.00` never reads the requirement as the balance.
const CREDIT_UNIT_WORDS: [&str; 11] = [
    "credit",
    "credits",
    "usdc",
    "micro-usdc",
    "usd",
    "balance",
    "funds",
    "is",
    "remaining",
    "left",
    "now",
];

/// Numbers that follow each whole-word occurrence of `key` in lowercased `s`,
/// past separators (`:`, `=`, `$`, `,`, quotes) and at most one unit word
/// (see [`CREDIT_UNIT_WORDS`]). A leading `-` is read as a sign.
fn numbers_after(s: &str, key: &str) -> Vec<f64> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = s[from..].find(key) {
        let at = from + i;
        from = at + key.len();
        let boundary = s[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if !boundary {
            continue;
        }
        let rest = &s[from..];
        if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let rest = skip_separators(rest);
        if let Some(n) = leading_number(rest) {
            out.push(n);
            continue;
        }
        let word_end = rest
            .find(|c: char| !(c.is_ascii_alphabetic() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        if CREDIT_UNIT_WORDS.contains(&&rest[..word_end])
            && let Some(n) = leading_number(skip_separators(&rest[word_end..]))
        {
            out.push(n);
        }
    }
    out
}

/// Whether lowercased `s` holds `phrase` not glued to a preceding digit
/// (`10 credits` is not `0 credits`).
fn has_phrase(s: &str, phrase: &str) -> bool {
    s.match_indices(phrase).any(|(i, _)| {
        s[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_digit() && c != '.')
    })
}

/// The human-readable message of an upstream error body: JSON
/// `error.message`, `message`, `detail` or a string `error`, else the body
/// itself, trimmed.
pub(crate) fn extract_error_message(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        let found = [
            v.pointer("/error/message"),
            v.get("message"),
            v.get("detail"),
            v.get("error"),
        ]
        .into_iter()
        .flatten()
        .find_map(|m| m.as_str().map(str::trim).filter(|m| !m.is_empty()));
        if let Some(m) = found {
            return m.to_string();
        }
    }
    trimmed.to_string()
}

/// Classify an upstream credit error (an HTTP `402`, or a `400` / in-stream
/// error that names credit) into [`ErrorKind::CreditReservation`] (credit is
/// left, just not enough for this request) or [`ErrorKind::CreditExhausted`]
/// (none left, or the body does not say). Deterministic and regex-free.
pub(crate) fn classify_credit_body(body: &str) -> ErrorKind {
    let lower = body.to_lowercase();
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(kind) = classify_credit_json(&v, &lower)
    {
        return kind;
    }
    let available = numbers_after(&lower, "available");
    let afford = numbers_after(&lower, "can only afford");
    let balance = numbers_after(&lower, "balance");
    let zero = available
        .iter()
        .chain(&afford)
        .chain(&balance)
        .any(|n| *n <= 0.0)
        || ZERO_CREDIT_PHRASES.iter().any(|p| has_phrase(&lower, p));
    if zero {
        return ErrorKind::CreditExhausted;
    }
    if afford.iter().any(|n| *n > 0.0) {
        return ErrorKind::CreditReservation;
    }
    if available.iter().chain(&balance).any(|n| *n > 0.0) && has_reservation_signal(&lower) {
        return ErrorKind::CreditReservation;
    }
    if MAX_TOKENS_GUIDANCE.iter().any(|g| lower.contains(g)) {
        return ErrorKind::CreditReservation;
    }
    ErrorKind::CreditExhausted
}

/// Output tokens a credit-reservation error says the account can still
/// afford: a positive `affordable_tokens` (top level or in `error`), else the
/// number after "can only afford" (OpenRouter). Deterministic and regex-free.
pub(crate) fn credit_affordable_tokens(body: &str) -> Option<u64> {
    // Whole tokens only: `0.5` affords none.
    let tokens = |n: f64| (n.is_finite() && n >= 1.0).then_some(n as u64);
    if let Ok(v) = serde_json::from_str::<Value>(body.trim())
        && let Some(top) = v.as_object()
    {
        for o in std::iter::once(top).chain(top.get("error").and_then(Value::as_object)) {
            let found = o
                .get("affordable_tokens")
                .and_then(json_credit_number)
                .and_then(tokens);
            if found.is_some() {
                return found;
            }
        }
    }
    numbers_after(&body.to_lowercase(), "can only afford")
        .into_iter()
        .find_map(tokens)
}

/// `subreason` the ChatGPT backend sets when an account's plan does not
/// include the requested model.
pub const MODEL_NOT_IN_ACCESSIBLE_CATALOG: &str = "model_not_in_accessible_catalog";

/// Short reason for a Codex refusal recognised by its sentence alone.
pub const CODEX_CHATGPT_ACCOUNT: &str = "codex_chatgpt_account";

/// Start of the lock and skip reason for an account whose plan refuses a
/// model; the short code from [`account_model_unsupported`] follows in
/// brackets. The planner reads it back off model locks (see
/// [`is_plan_exclusion_reason`]), so it is only ever built by
/// [`plan_exclusion_reason`].
pub const PLAN_EXCLUSION_REASON_PREFIX: &str = "plan does not include this model";

/// The lock and skip reason for a plan refusal with short `code`.
pub fn plan_exclusion_reason(code: &str) -> String {
    format!("{PLAN_EXCLUSION_REASON_PREFIX} ({code})")
}

/// Whether a lock reason says the account's plan does not include the model
/// (built by [`plan_exclusion_reason`]).
pub fn is_plan_exclusion_reason(reason: &str) -> bool {
    let r = reason.trim_start().to_ascii_lowercase();
    r.starts_with(PLAN_EXCLUSION_REASON_PREFIX) || r.contains(MODEL_NOT_IN_ACCESSIBLE_CATALOG)
}

/// Whether an upstream HTTP 400 body says this account's plan does not
/// include `model` (as opposed to a malformed request). Such a refusal is
/// scoped to the (account, model) pair: another account may serve it.
///
/// Returns a short fixed reason, never upstream text. Only fields the
/// provider writes are read, so request values echoed back in a validation
/// error can never match:
/// - `error.subreason` or `detail.subreason` equal to
///   [`MODEL_NOT_IN_ACCESSIBLE_CATALOG`];
/// - a top-level `detail` or `error.message` string that starts with the
///   Codex sentence naming exactly this model.
///
/// A body that is not JSON never matches, nor does `code: model_not_found`
/// on its own (the generic unknown-model error, which must fail fast).
pub fn account_model_unsupported(body: &str, model: &str) -> Option<&'static str> {
    let v: Value = serde_json::from_str(body).ok()?;
    let subreason = |field: &str| {
        v.get(field)
            .and_then(|o| o.get("subreason"))
            .and_then(Value::as_str)
    };
    if subreason("error") == Some(MODEL_NOT_IN_ACCESSIBLE_CATALOG)
        || subreason("detail") == Some(MODEL_NOT_IN_ACCESSIBLE_CATALOG)
    {
        return Some(MODEL_NOT_IN_ACCESSIBLE_CATALOG);
    }
    let sentence = format!(
        "the '{}' model is not supported when using codex with a chatgpt account",
        model.to_ascii_lowercase()
    );
    let anchored = |s: Option<&str>| {
        s.is_some_and(|s| s.trim_start().to_ascii_lowercase().starts_with(&sentence))
    };
    if anchored(v.get("detail").and_then(Value::as_str))
        || anchored(v.pointer("/error/message").and_then(Value::as_str))
    {
        return Some(CODEX_CHATGPT_ACCOUNT);
    }
    None
}

/// Whether an upstream answer says, definitively, that the requested model
/// (`requested`, sent upstream as `upstream`) does not exist, so a wildcard
/// route may cache the miss and fail repeats fast.
///
/// Strict on purpose: only a 400 or 404 whose JSON body carries a
/// structured not-found marker counts:
///
/// - OpenAI / Codex: `error.code` or `detail.code` is `model_not_found`;
/// - Anthropic: `error.type` is `not_found_error`;
/// - Gemini: `error.status` is `NOT_FOUND` (or `error.code` is `404`).
///
/// The miss must also be about *this* model, not another one the request
/// referenced (a tool's model, a fallback list, cached content): an
/// `error.param` other than `model` never counts, and a message, when the
/// error carries one, must name `requested` or `upstream` as a whole id
/// unless `param` is `model`. Anthropic and Gemini errors need that message.
///
/// Never a plan refusal ([`account_model_unsupported`]: the model exists,
/// this account may not use it), and never a 401 / 403 / 429 / 5xx, an
/// in-stream error (no status) or a body that is not JSON.
pub fn is_definitive_model_not_found(
    status: Option<http::StatusCode>,
    body: &str,
    requested: &str,
    upstream: &str,
) -> bool {
    if !matches!(
        status,
        Some(http::StatusCode::BAD_REQUEST | http::StatusCode::NOT_FOUND)
    ) {
        return false;
    }
    if account_model_unsupported(body, requested).is_some()
        || account_model_unsupported(body, upstream).is_some()
    {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let str_at = |p: &str| v.pointer(p).and_then(Value::as_str);
    let param = str_at("/error/param").or_else(|| str_at("/detail/param"));
    if param.is_some_and(|p| p != "model") {
        return false;
    }
    let param_is_model = param == Some("model");
    let message = str_at("/error/message").or_else(|| str_at("/detail/message"));
    let names_model = || {
        param_is_model
            || message
                .is_some_and(|m| mentions_model_id(m, requested) || mentions_model_id(m, upstream))
    };
    if str_at("/error/code") == Some("model_not_found")
        || str_at("/detail/code") == Some("model_not_found")
    {
        // A bare code with no message is about the request's own model.
        return message.is_none() || names_model();
    }
    if str_at("/error/type") == Some("not_found_error") {
        return message.is_some() && names_model();
    }
    let gemini_not_found = str_at("/error/status") == Some("NOT_FOUND")
        || v.pointer("/error/code").and_then(Value::as_u64) == Some(404);
    gemini_not_found && message.is_some() && names_model()
}

/// Whether `message` names `id` as a whole model id (ASCII
/// case-insensitive): the bytes around it are not letters, digits, `-` or
/// `_`, so `gpt-9` is not found inside `gpt-9-mini` and `o1` not inside
/// `o1-pro`. `.`, `:`, `@` and `+` are legal inside ids, so they count as
/// part of the id when an id byte lies beyond them: `gpt-7` is not found
/// inside `gpt-7.1-mini` or `gpt-7:beta`, but is in "model gpt-7." or
/// "gpt-7: not found".
pub fn mentions_model_id(message: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let hay = message.to_ascii_lowercase();
    let needle = id.to_ascii_lowercase();
    let part = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let joiner = |b: u8| matches!(b, b'.' | b':' | b'@' | b'+');
    let bytes = hay.as_bytes();
    // Whether the id goes on at byte `at`, `next` being the byte past it.
    let continues = |at: usize, next: Option<usize>| {
        part(bytes[at]) || (joiner(bytes[at]) && next.is_some_and(|n| part(bytes[n])))
    };
    let mut from = 0;
    while let Some(i) = hay[from..].find(&needle) {
        let start = from + i;
        let end = start + needle.len();
        let before_ok = start == 0 || !continues(start - 1, (start - 1).checked_sub(1));
        let after_ok =
            end == bytes.len() || !continues(end, Some(end + 1).filter(|n| *n < bytes.len()));
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
        while !hay.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// Whether a harness's free-form turn error says the model itself is
/// unknown or unavailable: it names one of `ids` as a whole id (see
/// [`mentions_model_id`]) next to an unknown-model phrase. A Codex plan
/// refusal ("not supported when using Codex with a ChatGPT account": the
/// model exists, this account may not use it) never counts, nor does any
/// limit or overload message.
pub fn harness_model_unknown(message: &str, ids: &[&str]) -> bool {
    const PHRASES: [&str; 9] = [
        "not found",
        "not_found",
        "unknown model",
        "does not exist",
        "invalid model",
        "unsupported model",
        "model not supported",
        "no such model",
        "not a valid model",
    ];
    let m = message.to_ascii_lowercase();
    if m.contains("when using codex") || m.contains("rate limit") || m.contains("usage limit") {
        return false;
    }
    PHRASES.iter().any(|p| m.contains(p)) && ids.iter().any(|id| mentions_model_id(message, id))
}

/// [`classify_error_text`] with the client-controlled model names in `ids`
/// (requested, canonical, upstream) masked out of the limit checks: an error
/// that merely echoes a wildcard-routed name such as `claude-quota` or
/// `gpt-tpm` is not a limit, so it never locks an account.
///
/// The credit and validation guards read the **unmasked** text first: a
/// client-chosen name (say `value`, behind a catch-all `*` wildcard) must
/// not mask the validation wording (`invalid value`) away and let the rest
/// of the message read as a quota. Credit sentences and validation phrases
/// hold spaces, which no routable model name does, so masking never has to
/// apply to them.
pub fn classify_error_text_masking(kind_hint: &str, message: &str, ids: &[&str]) -> ErrorKind {
    if is_content_policy_refusal(kind_hint) {
        return ErrorKind::Invalid;
    }
    let raw = format!("{kind_hint} {message}").to_ascii_lowercase();
    let masked = format!(
        "{} {}",
        mask_model_ids(kind_hint, ids),
        mask_model_ids(message, ids)
    );
    if is_explicit_credit_error(kind_hint, message) {
        return classify_credit_body(&masked);
    }
    if is_validation_error(kind_hint, &raw) {
        return ErrorKind::Invalid;
    }
    classify_unguarded(&masked)
}

/// Re-read an in-stream error's kind with `ids` masked (see
/// [`classify_error_text_masking`]). `message` is a decoder's
/// `"<type>: <message>"`. Left as `kind` when it names none of `ids`.
pub fn reclassify_stream_error(kind: ErrorKind, message: &str, ids: &[&str]) -> ErrorKind {
    let lower = message.to_ascii_lowercase();
    if !ids
        .iter()
        .any(|id| !id.is_empty() && lower.contains(&id.to_ascii_lowercase()))
    {
        return kind;
    }
    let (hint, msg) = message.split_once(": ").unwrap_or(("", message));
    classify_error_text_masking(hint, msg, ids)
}

/// Classify a free-form upstream error into an [`ErrorKind`].
///
/// Per-minute (TPM/RPM) rate limiting is checked *before* the broad
/// `quota` / `limit reached` substrings, so a transient 429 never becomes a
/// one-hour hard lock. Explicit exhaustion markers (`insufficient_quota`,
/// `usage_limit_reached`, daily/weekly limits) always win, after a
/// content-policy code ([`CONTENT_POLICY_CODES`]), which is always `Invalid`.
pub fn classify_error_text(kind_hint: &str, message: &str) -> ErrorKind {
    // A content-policy refusal is the upstream's answer to the request, not
    // the target's state: the same everywhere, whatever its message says.
    if is_content_policy_refusal(kind_hint) {
        return ErrorKind::Invalid;
    }
    let s = format!("{kind_hint} {message}").to_ascii_lowercase();
    if is_explicit_credit_error(kind_hint, message) {
        return classify_credit_body(&s);
    }
    // A validation error echoes client input: nothing in it is a limit, so
    // a client cannot turn one into a quota lock by choosing the words.
    if is_validation_error(kind_hint, &s) {
        return ErrorKind::Invalid;
    }
    classify_unguarded(&s)
}

/// The limit / transient / auth reading of lowercased `s`, once the credit
/// and validation guards have passed.
fn classify_unguarded(s: &str) -> ErrorKind {
    if is_explicit_quota_exhaustion(s) {
        return ErrorKind::QuotaExhausted;
    }
    if is_short_window_rate_limit(s) {
        return ErrorKind::Transient;
    }
    if s.contains("quota") || s.contains("limit reached") {
        return ErrorKind::QuotaExhausted;
    }
    if s.contains("overload")
        || s.contains("capacity")
        || s.contains("unavailable")
        || s.contains("resource_exhausted")
        || s.contains("timeout")
        || s.contains("timed out")
        || s.contains("server_error")
        || s.contains("internal")
    {
        return ErrorKind::Transient;
    }
    if s.contains("authentication") || s.contains("unauthorized") || s.contains("permission") {
        return ErrorKind::Auth;
    }
    if s.contains("invalid_request")
        || s.contains("invalid argument")
        || s.contains("invalid_argument")
        || s.contains("context_length_exceeded")
    {
        return ErrorKind::Invalid;
    }
    ErrorKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sniffs_the_four_upstream_image_types() {
        assert_eq!(
            sniff_image_type(b"\x89PNG\r\n\x1a\n\0\0"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_type(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_type(b"GIF89a.."), Some("image/gif"));
        assert_eq!(
            sniff_image_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_image_type(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(sniff_image_type(b"<!doctype html>"), None);
        assert_eq!(sniff_image_type(b""), None);
    }

    #[test]
    fn data_urls_parse_in_any_case_and_get_a_usable_media_type() {
        use base64::Engine;
        let b64 = |u: &str| match ImageSource::from_url(u) {
            ImageSource::Base64 { media_type, data } => Some((media_type, data)),
            ImageSource::Url { .. } => None,
        };
        let png = Some(("image/png".to_string(), "AAAA".to_string()));
        assert_eq!(b64("data:image/png;base64,AAAA"), png);
        assert_eq!(b64("DATA:Image/PNG;BASE64,AAAA"), png);
        assert_eq!(b64(" data:image/png;name=a.png;base64,AAAA "), png);
        assert_eq!(b64("data:image/png;charset=utf-8;base64,AAAA"), png);
        assert_eq!(
            b64("data:image/jpg;base64,AAAA"),
            Some(("image/jpeg".into(), "AAAA".into()))
        );
        // No media type: the bytes name it, padded or not.
        let enc = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let full = enc(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        assert_eq!(
            b64(&format!("data:;base64,{full}")),
            Some(("image/png".into(), full))
        );
        let short = enc(b"\x89PNG\r\n\x1a\n\0\0");
        assert!(short.ends_with("=="), "{short}");
        assert_eq!(
            b64(&format!("data:;base64,{short}")).unwrap().0,
            "image/png"
        );
        let gif = enc(b"GIF89a\x01\0\x01\0");
        assert_eq!(b64(&format!("data: ;base64,{gif}")).unwrap().0, "image/gif");
        // No media type and no known bytes, not base64, or not a data URL:
        // stays a URL.
        let text = enc(b"hello world, not an image");
        assert_eq!(b64(&format!("data:;base64,{text}")), None);
        assert_eq!(b64("data:;base64,AAAA"), None);
        assert_eq!(b64("data:image/svg+xml,<svg/>"), None);
        assert_eq!(b64("data:image/png;base64"), None);
        assert_eq!(b64("https://example.com/a.png"), None);
        assert_eq!(b64(""), None);
    }

    #[test]
    fn data_urls_the_parsers_could_not_inline_are_refused() {
        let req = |url: &str| CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    ContentPart::Text { text: "q".into() },
                    ContentPart::Image {
                        source: ImageSource::from_url(url),
                    },
                ],
            }],
            ..Default::default()
        };
        assert!(req("https://example.com/a.png").check_image_urls().is_ok());
        assert!(req("data:image/png;base64,AAAA").check_image_urls().is_ok());
        assert_eq!(
            req("data:;base64,AAAA").check_image_urls(),
            Err(
                "image data URL has no media type, and its bytes are of no known image type".into()
            )
        );
        assert_eq!(
            req("DATA:image/svg+xml,<svg/>").check_image_urls(),
            Err("image data URL is not base64".into())
        );
        // No comma, so no payload: refused in any case, never sent on as a URL.
        for url in ["data:image/png;base64", " Data:image/png;base64 ", "data:"] {
            assert_eq!(
                req(url).check_image_urls(),
                Err("image data URL has no data".into()),
                "{url:?}"
            );
        }
    }

    #[test]
    fn iso_bmff_images_are_sniffed_by_their_brand() {
        let ftyp = |major: &[u8], compatible: &[&[u8]]| {
            let size = 16 + 4 * compatible.len();
            let mut b = (size as u32).to_be_bytes().to_vec();
            b.extend_from_slice(b"ftyp");
            b.extend_from_slice(major);
            b.extend_from_slice(&[0, 0, 0, 0]);
            for c in compatible {
                b.extend_from_slice(c);
            }
            b.extend_from_slice(b"\0\0\0\x08meta");
            b
        };
        assert_eq!(sniff_image_type(&ftyp(b"avif", &[])), Some("image/avif"));
        assert_eq!(sniff_image_type(&ftyp(b"avis", &[])), Some("image/avif"));
        assert_eq!(sniff_image_type(&ftyp(b"heic", &[])), Some("image/heic"));
        assert_eq!(sniff_image_type(&ftyp(b"heix", &[])), Some("image/heic"));
        // The generic HEIF brand takes the first image brand it is compatible with.
        assert_eq!(
            sniff_image_type(&ftyp(b"mif1", &[b"miaf", b"avif"])),
            Some("image/avif")
        );
        assert_eq!(
            sniff_image_type(&ftyp(b"mif1", &[b"heic", b"mif1"])),
            Some("image/heic")
        );
        assert_eq!(sniff_image_type(&ftyp(b"mif1", &[])), Some("image/heif"));
        // A brand past the box's end is not read.
        let mut short = ftyp(b"mif1", &[b"avif"]);
        short[3] = 16;
        assert_eq!(sniff_image_type(&short), Some("image/heif"));
        // Video and other ISO-BMFF files are not images.
        assert_eq!(sniff_image_type(&ftyp(b"isom", &[b"avif"])), None);
        assert_eq!(sniff_image_type(&ftyp(b"mp42", &[])), None);
        assert_eq!(sniff_image_type(b"\0\0\0\x18ftyp"), None);
        // A data URL with no media type is typed from its first 12 bytes.
        use base64::Engine;
        let heic = base64::engine::general_purpose::STANDARD.encode(ftyp(b"heic", &[b"mif1"]));
        assert_eq!(
            ImageSource::from_url(&format!("data:;base64,{heic}")),
            ImageSource::Base64 {
                media_type: "image/heic".into(),
                data: heic
            }
        );
    }

    #[test]
    fn data_url_parses() {
        let s = ImageSource::from_url("data:image/png;base64,AAAA");
        assert_eq!(
            s,
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "AAAA".into()
            }
        );
        assert_eq!(s.as_data_url(), "data:image/png;base64,AAAA");
        assert!(matches!(
            ImageSource::from_url("https://x/y.png"),
            ImageSource::Url { .. }
        ));
    }

    #[test]
    fn classifier() {
        assert_eq!(
            classify_error_text("overloaded_error", "Overloaded"),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error_text("", "insufficient_quota"),
            ErrorKind::QuotaExhausted
        );
        assert_eq!(
            classify_error_text("invalid_request_error", "bad"),
            ErrorKind::Invalid
        );
        // Codex reports an oversized prompt in-stream with this code.
        assert_eq!(
            classify_error_text(
                "context_length_exceeded",
                "Your input exceeds the context window of this model."
            ),
            ErrorKind::Invalid
        );
    }

    const USDC_RESERVATION_PAYLOAD: &str = "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 1151431 (input bound 1048576, output bound 65536 tokens). Lower max_tokens or shorten the input.";

    #[test]
    fn credit_bodies_split_reservation_from_exhaustion() {
        use ErrorKind::{CreditExhausted as Ex, CreditReservation as Res};
        let cases: &[(&str, ErrorKind)] = &[
            (USDC_RESERVATION_PAYLOAD, Res),
            (
                "Insufficient USDC credit for the request reservation: requires 1371669 micro-USDC, available 0 (input bound 1048576, output bound 65536 tokens)",
                Ex,
            ),
            (
                "This request requires more credits, or fewer max_tokens. You requested up to 65536 tokens, but can only afford 12000.",
                Res,
            ),
            (
                "This request requires more credits, or fewer max_tokens. You requested up to 65536 tokens, but can only afford 0.",
                Ex,
            ),
            ("Insufficient credit: available 0.5, requires 1.0", Res),
            ("available: $1,250.75 but this request requires $2,000", Res),
            ("", Ex),
            ("Payment Required", Ex),
            ("Your credit balance is too low to access the API.", Ex),
            ("You have 0 credits left", Ex),
            ("You have 10 credits left", Ex),
            ("Account is out of credits", Ex),
            ("Insufficient balance: balance $0.00", Ex),
            ("Please use fewer max_tokens for this model", Res),
            (
                r#"{"error":{"message":"insufficient credit","available_micro_usdc":"0"}}"#,
                Ex,
            ),
            (
                r#"{"error":{"message":"insufficient credit for this request","available_micro_usdc":1151431}}"#,
                Res,
            ),
            (r#"{"affordable_tokens": 4096, "message": "nope"}"#, Res),
            (r#"{"remaining_credits": 0}"#, Ex),
            (r#"{"available": 5, "message": "insufficient credit"}"#, Ex),
            ("service unavailable", Ex),
            // Negative balances are empty, whatever the request needs.
            ("Insufficient credit: available -5", Ex),
            ("Insufficient credit: available -2500, requires 100", Ex),
            ("Insufficient balance: balance: -$0.12, requires $1.00", Ex),
            (
                "Insufficient credit: available: - $3.20 for this request",
                Ex,
            ),
            // A positive balance short of the request is a reservation.
            ("Insufficient balance: requires $2.00, balance $1.50", Res),
            (
                "Insufficient balance: balance $1.50 but this request requires $2.00",
                Res,
            ),
        ];
        for (body, want) in cases {
            assert_eq!(classify_credit_body(body), *want, "{body}");
        }
    }

    #[test]
    fn in_stream_credit_errors_classify_as_credit() {
        assert_eq!(
            classify_error_text("payment_required", USDC_RESERVATION_PAYLOAD),
            ErrorKind::CreditReservation
        );
        assert_eq!(
            classify_error_text("insufficient_credit", "You have no credits"),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            classify_error_text("invalid_request_error", "Your credit balance is too low"),
            ErrorKind::CreditExhausted
        );
        // Subscription quota stays quota, not credit.
        assert_eq!(
            classify_error_text("insufficient_quota", "You exceeded your current quota"),
            ErrorKind::QuotaExhausted
        );
    }

    #[test]
    fn in_stream_validation_echoes_never_read_as_credit() {
        // A client-chosen value echoed back inside a validation error.
        assert_eq!(
            classify_error_text(
                "invalid_request_error",
                "messages.0.content.0: Input tag 'your credit balance is too low' found using 'type' does not match any of the expected tags"
            ),
            ErrorKind::Invalid
        );
        assert_eq!(
            classify_error_text(
                "invalid_request_error",
                "Invalid value: 'out of credits'. Supported values are: 'none', 'auto' and 'required'."
            ),
            ErrorKind::Invalid
        );
        assert_eq!(
            classify_error_text("invalid_value", "Out of credits"),
            ErrorKind::Invalid,
            "a validation code wins over the message"
        );
        // Nor do echoed limit words become a quota lock.
        assert_eq!(
            classify_error_text(
                "invalid_request_error",
                "tools.0.type: Input tag 'daily limit reached for billing' found using 'type' does not match any of the expected tags"
            ),
            ErrorKind::Invalid
        );
        // The upstream's own billing error still is one.
        assert_eq!(
            classify_error_text(
                "invalid_request_error",
                "Your credit balance is too low to access the API."
            ),
            ErrorKind::CreditExhausted
        );
        assert_eq!(
            classify_error_text("", "Error: insufficient credits for this request"),
            ErrorKind::CreditExhausted
        );
    }

    #[test]
    fn billing_sentences_count_only_at_the_start() {
        assert!(is_billing_sentence(
            "Your credit balance is too low to access the API."
        ));
        assert!(is_billing_sentence("  error: Out of credits"));
        assert!(!is_billing_sentence(
            "tool_choice: 'out of credits' is not one of the choices"
        ));
        assert!(!is_billing_sentence("Out of credits: Invalid value"));
        assert!(!is_billing_sentence(""));
        assert!(is_explicit_credit_error(
            "",
            r#"{"error":{"code":"insufficient_credits"}}"#
        ));
        assert!(!is_explicit_credit_error(
            "",
            r#"{"error":{"code":"invalid_value","message":"Out of credits"}}"#
        ));
    }

    #[test]
    fn affordable_tokens_are_read_from_json_or_the_openrouter_sentence() {
        let cases: &[(&str, Option<u64>)] = &[
            (
                "This request requires more credits, or fewer max_tokens. You requested up to 65536 tokens, but can only afford 12000.",
                Some(12_000),
            ),
            (
                r#"{"error":{"code":402,"message":"This request requires more credits, or fewer max_tokens. You requested up to 32000 tokens, but can only afford 12,345. To increase, visit https://example.com/credits"}}"#,
                Some(12_345),
            ),
            (
                r#"{"affordable_tokens": 4096, "message": "nope"}"#,
                Some(4_096),
            ),
            (r#"{"error": {"affordable_tokens": "2048"}}"#, Some(2_048)),
            (r#"{"error": {"affordable_tokens": 1500.9}}"#, Some(1_500)),
            // JSON wins over the sentence.
            (
                r#"{"affordable_tokens": 3000, "message": "can only afford 9000"}"#,
                Some(3_000),
            ),
            // Nothing affordable, or nothing said.
            ("but can only afford 0.", None),
            ("but can only afford 0.5 tokens", None),
            (r#"{"affordable_tokens": 0}"#, None),
            (r#"{"affordable_tokens": -5}"#, None),
            (USDC_RESERVATION_PAYLOAD, None),
            ("Payment Required", None),
            ("", None),
            ("you can only afford_more 500", None),
        ];
        for (body, want) in cases {
            assert_eq!(credit_affordable_tokens(body), *want, "{body}");
        }
    }

    #[test]
    fn number_scan_respects_word_boundaries() {
        assert_eq!(
            numbers_after("unavailable 0", "available"),
            Vec::<f64>::new()
        );
        assert_eq!(
            numbers_after("available_credits: 0", "available"),
            Vec::<f64>::new()
        );
        assert_eq!(
            numbers_after("available credits: 0", "available"),
            vec![0.0]
        );
        assert_eq!(
            numbers_after("available 1151431.", "available"),
            vec![1151431.0]
        );
        assert_eq!(numbers_after("available=0.5", "available"), vec![0.5]);
        assert_eq!(numbers_after("available -2500", "available"), vec![-2500.0]);
        assert_eq!(numbers_after("balance: -$0.12", "balance"), vec![-0.12]);
        assert_eq!(numbers_after("balance is 0", "balance"), vec![0.0]);
        // Only unit words are skipped: the requirement is not the balance.
        assert_eq!(
            numbers_after("balance: requires $2.00", "balance"),
            Vec::<f64>::new()
        );
    }

    #[test]
    fn error_messages_are_extracted_from_json_envelopes() {
        assert_eq!(
            extract_error_message(r#"{"error":{"type":"x","message":" Not enough credits "}}"#),
            "Not enough credits"
        );
        assert_eq!(extract_error_message(r#"{"message":"m"}"#), "m");
        assert_eq!(extract_error_message(r#"{"detail":"d"}"#), "d");
        assert_eq!(extract_error_message(r#"{"error":"e"}"#), "e");
        assert_eq!(
            extract_error_message(r#"{"error":{"code":402}}"#),
            r#"{"error":{"code":402}}"#
        );
        assert_eq!(extract_error_message("  plain text "), "plain text");
    }

    #[test]
    fn raw_items_and_refusals_are_progress() {
        assert!(
            StreamEvent::RawItem {
                item: serde_json::json!({"type": "custom_tool_call"})
            }
            .is_progress()
        );
        assert!(StreamEvent::RefusalDelta { text: "No.".into() }.is_progress());
        assert!(!StreamEvent::RefusalDelta { text: "".into() }.is_progress());
    }

    #[test]
    fn signatures_alone_are_not_progress() {
        assert!(
            !StreamEvent::SignatureDelta {
                signature: "EqQBCkgIBRAB".into()
            }
            .is_progress()
        );
        assert!(
            !StreamEvent::SignatureDelta {
                signature: String::new()
            }
            .is_progress()
        );
        assert!(!StreamEvent::ThinkingDelta { text: "".into() }.is_progress());
    }

    #[test]
    fn keepalive_is_progress_but_not_output() {
        let text = |t: &str| StreamEvent::TextDelta { text: t.into() };
        let think = |t: &str| StreamEvent::ThinkingDelta { text: t.into() };
        // (event, is_progress, is_output)
        let table = [
            (StreamEvent::Keepalive, true, false),
            (StreamEvent::Progress, true, true),
            (text("hi"), true, true),
            (text(""), false, false),
            (think("hmm"), true, true),
            (think(""), false, false),
            (StreamEvent::RefusalDelta { text: "No.".into() }, true, true),
            (
                StreamEvent::ToolCallStart {
                    id: "t".into(),
                    name: "f".into(),
                },
                true,
                true,
            ),
            (
                StreamEvent::ToolCallDelta {
                    id: "t".into(),
                    arguments: "{}".into(),
                },
                true,
                true,
            ),
            (
                StreamEvent::ImageOutput {
                    media_type: "image/png".into(),
                    data: "AA==".into(),
                },
                true,
                true,
            ),
            (
                StreamEvent::RawItem {
                    item: serde_json::json!({"type": "custom_tool_call"}),
                },
                true,
                true,
            ),
            (
                StreamEvent::Stop {
                    reason: "refusal".into(),
                },
                true,
                true,
            ),
            (
                StreamEvent::Stop {
                    reason: "end_turn".into(),
                },
                false,
                false,
            ),
            (
                StreamEvent::SignatureDelta {
                    signature: "EqQB".into(),
                },
                false,
                false,
            ),
            (
                StreamEvent::Usage {
                    usage: Usage::default(),
                },
                false,
                false,
            ),
            (
                StreamEvent::MessageStart {
                    id: None,
                    model: None,
                },
                false,
                false,
            ),
        ];
        for (ev, progress, output) in table {
            assert_eq!(ev.is_progress(), progress, "progress {ev:?}");
            assert_eq!(ev.is_output(), output, "output {ev:?}");
        }
    }

    #[test]
    fn only_a_refusal_stop_is_progress() {
        let stop = |r: &str| StreamEvent::Stop { reason: r.into() };
        assert!(stop("refusal").is_progress());
        for r in ["end_turn", "max_tokens", "tool_use", "stop_sequence", ""] {
            assert!(!stop(r).is_progress(), "{r}");
        }
        assert!(
            !StreamEvent::Usage {
                usage: Usage::default()
            }
            .is_progress()
        );
    }

    #[test]
    fn per_minute_rate_limits_are_transient_not_hard() {
        for (k, m) in [
            (
                "rate_limit_exceeded",
                "Rate limit reached for gpt-x in organization org-1 on tokens per min (TPM): Limit 30000",
            ),
            (
                "rate_limit_error",
                "This request would exceed your organization's rate limit of 50,000 input tokens per minute",
            ),
            (
                "RESOURCE_EXHAUSTED",
                "Quota exceeded for metric: generate_content_requests_per_minute",
            ),
            ("", "Too Many Requests"),
        ] {
            assert_eq!(classify_error_text(k, m), ErrorKind::Transient, "{m}");
        }
        for (k, m) in [
            ("insufficient_quota", "You exceeded your current quota"),
            ("usage_limit_reached", "The usage limit has been reached"),
            (
                "RESOURCE_EXHAUSTED",
                "Quota exceeded for metric: generate_content_requests_per_day",
            ),
            ("", "monthly quota exhausted"),
            ("", "5-hour limit reached"),
        ] {
            assert_eq!(classify_error_text(k, m), ErrorKind::QuotaExhausted, "{m}");
        }
    }

    const TERRA: &str = "gpt-6.1-terra";

    /// The real ChatGPT backend refusal (prose + structured subreason).
    fn real_codex_refusal(model: &str) -> String {
        let msg = format!(
            "The '{model}' model is not supported when using Codex with a ChatGPT account."
        );
        json!({
            "detail": msg,
            "error": {
                "type": "invalid_request_error",
                "code": "model_not_found",
                "message": msg,
                "subreason": "model_not_in_accessible_catalog"
            }
        })
        .to_string()
    }

    #[test]
    fn plan_exclusion_reasons_are_recognised_and_nothing_else_is() {
        for code in [MODEL_NOT_IN_ACCESSIBLE_CATALOG, CODEX_CHATGPT_ACCOUNT] {
            let reason = plan_exclusion_reason(code);
            assert_eq!(reason, format!("plan does not include this model ({code})"));
            assert!(is_plan_exclusion_reason(&reason), "{reason}");
        }
        for other in [
            "upstream does not serve this model (model_not_found)",
            "harness rejected this model",
            "EXHAUSTED:seven_day",
            "529",
        ] {
            assert!(!is_plan_exclusion_reason(other), "{other}");
        }
    }

    #[test]
    fn account_model_unsupported_matches_provider_fields() {
        assert_eq!(
            account_model_unsupported(&real_codex_refusal(TERRA), TERRA),
            Some(MODEL_NOT_IN_ACCESSIBLE_CATALOG)
        );
        // The subreason alone, without any prose.
        for body in [
            json!({"error": {"type": "invalid_request_error", "code": "model_not_found", "subreason": "model_not_in_accessible_catalog"}}),
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "no", "subreason": "model_not_in_accessible_catalog"}}),
            json!({"detail": {"subreason": "model_not_in_accessible_catalog"}}),
        ] {
            assert_eq!(
                account_model_unsupported(&body.to_string(), TERRA),
                Some(MODEL_NOT_IN_ACCESSIBLE_CATALOG),
                "{body}"
            );
        }
        // The sentence alone, anchored on this model, in either field.
        let msg = format!(
            "The '{TERRA}' model is not supported when using Codex with a ChatGPT account."
        );
        for body in [json!({"detail": msg}), json!({"error": {"message": msg}})] {
            assert_eq!(
                account_model_unsupported(&body.to_string(), TERRA),
                Some(CODEX_CHATGPT_ACCOUNT),
                "{body}"
            );
        }
        // Case-insensitive on the model and the sentence.
        let upper = json!({"detail": msg.to_uppercase()}).to_string();
        assert!(account_model_unsupported(&upper, TERRA).is_some());
    }

    #[test]
    fn definitive_model_not_found_is_strict() {
        use http::StatusCode as S;
        let m = "gpt-9";
        let nf = |status: S, body: &str| is_definitive_model_not_found(Some(status), body, m, m);
        for (status, body) in [
            (
                S::NOT_FOUND,
                r#"{"error":{"code":"model_not_found","message":"The model `gpt-9` does not exist"}}"#,
            ),
            (S::BAD_REQUEST, r#"{"detail":{"code":"model_not_found"}}"#),
            (S::NOT_FOUND, r#"{"error":{"code":"model_not_found"}}"#),
            (
                S::NOT_FOUND,
                r#"{"error":{"code":"model_not_found","param":"model","message":"no such model"}}"#,
            ),
            (
                S::NOT_FOUND,
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: GPT-9"}}"#,
            ),
            (
                S::NOT_FOUND,
                r#"{"error":{"code":404,"status":"NOT_FOUND","message":"models/gpt-9 is not found for API version v1beta"}}"#,
            ),
            (
                S::BAD_REQUEST,
                r#"{"error":{"status":"NOT_FOUND","message":"Requested model gpt-9."}}"#,
            ),
        ] {
            assert!(nf(status, body), "{body}");
        }
        let code_only = r#"{"error":{"code":"model_not_found"}}"#;
        // Wrong status classes never count, nor does an in-stream error.
        for status in [
            S::UNAUTHORIZED,
            S::FORBIDDEN,
            S::TOO_MANY_REQUESTS,
            S::INTERNAL_SERVER_ERROR,
            S::BAD_GATEWAY,
            S::SERVICE_UNAVAILABLE,
            S::OK,
        ] {
            assert!(!nf(status, code_only), "{status}");
        }
        assert!(!is_definitive_model_not_found(None, code_only, m, m));
        for body in [
            // Plan refusals: the model exists, this account may not use it.
            r#"{"error":{"code":"model_not_found","subreason":"model_not_in_accessible_catalog"}}"#,
            r#"{"detail":"The 'gpt-9' model is not supported when using Codex with a ChatGPT account."}"#,
            r#"{"error":{"code":"model_not_found","message":"The 'gpt-9' model is not supported when using Codex with a ChatGPT account."}}"#,
            // Other not-found errors and other invalid requests.
            r#"{"error":{"type":"not_found_error","message":"file not found"}}"#,
            r#"{"error":{"status":"NOT_FOUND","message":"project not found"}}"#,
            r#"{"error":{"type":"not_found_error","message":"model not found"}}"#,
            r#"{"error":{"status":"NOT_FOUND","message":"Requested Model not found"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"model is required"}}"#,
            r#"{"error":{"code":"context_length_exceeded"}}"#,
            "model_not_found",
            "",
        ] {
            assert!(
                !nf(S::BAD_REQUEST, body) && !nf(S::NOT_FOUND, body),
                "{body}"
            );
        }
    }

    #[test]
    fn harness_model_unknown_needs_the_model_and_a_phrase() {
        let ids = ["gpt-wild-1", "gpt-wild-1"];
        for yes in [
            "model `gpt-wild-1` not found",
            "Unknown model: gpt-wild-1",
            "The model gpt-wild-1 does not exist or you do not have access to it.",
            "invalid model: GPT-WILD-1",
        ] {
            assert!(harness_model_unknown(yes, &ids), "{yes}");
        }
        for no in [
            "internal failure",
            "model `gpt-other` not found",
            "model `gpt-wild-1-mini` not found",
            "file not found",
            "The 'gpt-wild-1' model is not supported when using Codex with a ChatGPT account.",
            "rate limit reached for gpt-wild-1, model not found in cache",
            "gpt-wild-1 is overloaded",
        ] {
            assert!(!harness_model_unknown(no, &ids), "{no}");
        }
    }

    #[test]
    fn model_not_found_for_another_model_never_counts() {
        use http::StatusCode as S;
        let (requested, upstream) = ("gpt-9", "gpt-9-2026-12-01");
        for body in [
            // A tool's or fallback's model, named in the message.
            r#"{"error":{"code":"model_not_found","message":"The model `gpt-4-tool` does not exist"}}"#,
            r#"{"error":{"code":"model_not_found","message":"The model `gpt-9-mini` does not exist"}}"#,
            r#"{"detail":{"code":"model_not_found","message":"unknown model o1-x"}}"#,
            // A parameter other than `model`.
            r#"{"error":{"code":"model_not_found","param":"tools[0].model","message":"The model `gpt-9` does not exist"}}"#,
            r#"{"error":{"code":"model_not_found","param":"models"}}"#,
            r#"{"error":{"type":"not_found_error","message":"model: claude-other"}}"#,
            r#"{"error":{"code":404,"status":"NOT_FOUND","message":"cachedContents/abc for model gemini-x is not found"}}"#,
        ] {
            for status in [S::BAD_REQUEST, S::NOT_FOUND] {
                assert!(
                    !is_definitive_model_not_found(Some(status), body, requested, upstream),
                    "{body}"
                );
            }
        }
        // The upstream id counts as well as the requested one.
        assert!(is_definitive_model_not_found(
            Some(S::NOT_FOUND),
            r#"{"error":{"code":"model_not_found","message":"The model `gpt-9-2026-12-01` does not exist"}}"#,
            requested,
            upstream,
        ));
        assert!(mentions_model_id("models/o1 not found", "o1"));
        assert!(!mentions_model_id("models/o1-pro not found", "o1"));
        assert!(!mentions_model_id("foo1 not found", "o1"));
        assert!(mentions_model_id("unknown model 'GPT-9'.", "gpt-9"));
        // `.:@+` are id bytes when the id goes on past them.
        assert!(!mentions_model_id(
            "The model `gpt-7.1-mini` does not exist",
            "gpt-7"
        ));
        for sibling in [
            "gpt-7:beta",
            "gpt-7@2026",
            "gpt-7+tools",
            "v1.gpt-7",
            "acme:gpt-7",
        ] {
            assert!(
                !mentions_model_id(&format!("model {sibling} not found"), "gpt-7"),
                "{sibling}"
            );
        }
        assert!(mentions_model_id("model gpt-7.", "gpt-7"));
        assert!(mentions_model_id("gpt-7: not found", "gpt-7"));
        assert!(mentions_model_id("model gpt-7. Try another", "gpt-7"));
        assert!(mentions_model_id(
            "unknown model gpt-7.1-mini",
            "gpt-7.1-mini"
        ));
        // A miss about the sibling (no `param`) never poisons `gpt-7`.
        assert!(!is_definitive_model_not_found(
            Some(S::NOT_FOUND),
            r#"{"error":{"code":"model_not_found","message":"The model `gpt-7.1-mini` does not exist"}}"#,
            "gpt-7",
            "gpt-7",
        ));
    }

    /// The vendor's public, generic `cyber_policy` refusal wording (the same
    /// for every request, carrying no prompt text), in the Codex backend's
    /// shape.
    const POLICY_MSG: &str = "This content was flagged for possible cybersecurity risk. \
        If this seems wrong, try rephrasing your request.";

    #[test]
    fn a_content_policy_code_is_an_invalid_request() {
        for hint in ["cyber_policy", "CYBER_POLICY", " cyber_policy "] {
            assert_eq!(
                classify_error_text(hint, POLICY_MSG),
                ErrorKind::Invalid,
                "{hint}"
            );
            assert_eq!(
                classify_error_text_masking(hint, POLICY_MSG, &["gpt-test"]),
                ErrorKind::Invalid,
                "{hint}"
            );
        }
        // The code wins over limit or outage wording in its message.
        for msg in [
            "quota exceeded",
            "usage_limit_reached",
            "server overloaded",
            "unauthorized",
        ] {
            assert_eq!(classify_error_text("cyber_policy", msg), ErrorKind::Invalid);
        }
        // As the Responses decoder formats it, re-read with a masked id: the
        // code alone makes it `Invalid`, whatever kind it arrived as.
        let formatted = format!("cyber_policy: {POLICY_MSG} (gpt-test)");
        assert_eq!(
            reclassify_stream_error(ErrorKind::Other, &formatted, &["gpt-test"]),
            ErrorKind::Invalid
        );
    }

    #[test]
    fn content_policy_words_in_the_message_alone_are_not_a_refusal() {
        // The code is the upstream's; message text may echo the client.
        for (hint, msg) in [
            ("error", "cyber_policy: This content was flagged."),
            ("server_error", "cyber_policy"),
            ("", "code=cyber_policy"),
            ("failed", "response failed"),
        ] {
            assert_ne!(
                classify_error_text(hint, msg),
                ErrorKind::Invalid,
                "{hint}: {msg}"
            );
            assert_ne!(
                classify_error_text_masking(hint, msg, &["gpt-test"]),
                ErrorKind::Invalid,
                "{hint}: {msg}"
            );
        }
        assert_eq!(
            classify_error_text("error", "cyber_policy: This content was flagged."),
            ErrorKind::Other
        );
        // Not a prefix or substring match on the code either.
        assert!(!is_content_policy_refusal("cyber_policy_x"));
        assert!(!is_content_policy_refusal("not_cyber_policy"));
        assert!(!is_content_policy_refusal(""));
        // Quota and transient readings are unchanged.
        assert_eq!(
            classify_error_text("insufficient_quota", "You exceeded your current quota"),
            ErrorKind::QuotaExhausted
        );
        assert_eq!(
            classify_error_text(
                "rate_limit_exceeded",
                "Rate limit reached on tokens per min (TPM)"
            ),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error_text("server_error", "An error occurred"),
            ErrorKind::Transient
        );
    }

    #[test]
    fn echoed_limit_words_in_model_names_are_not_limits() {
        let ids = ["claude-quota", "gpt-tpm", "gemini-overloaded"];
        for (hint, msg) in [
            ("not_found_error", "model: claude-quota"),
            ("error", "model gpt-tpm: not found"),
            ("NOT_FOUND", "models/gemini-overloaded is not found"),
            ("error", "unknown model CLAUDE-QUOTA"),
        ] {
            assert_ne!(
                classify_error_text_masking(hint, msg, &ids),
                ErrorKind::QuotaExhausted,
                "{msg}"
            );
            assert_ne!(
                classify_error_text_masking(hint, msg, &ids),
                ErrorKind::Transient,
                "{msg}"
            );
            let formatted = format!("{hint}: {msg}");
            let raw = classify_error_text(hint, msg);
            assert_eq!(
                reclassify_stream_error(raw, &formatted, &ids),
                classify_error_text_masking(hint, msg, &ids),
                "{msg}"
            );
        }
        // Unmasked, the echo alone would have read as a limit.
        assert_eq!(
            classify_error_text("error", "model: claude-quota"),
            ErrorKind::QuotaExhausted
        );
        assert_eq!(
            classify_error_text("error", "model gpt-tpm: not found"),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error_text("NOT_FOUND", "models/gemini-overloaded is not found"),
            ErrorKind::Transient
        );
        // A real limit next to an echoed name still counts.
        assert_eq!(
            classify_error_text_masking("rate_limit_error", "tpm exceeded for gpt-tpm", &ids),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error_text_masking("", "insufficient_quota on claude-quota", &ids),
            ErrorKind::QuotaExhausted
        );
        // An error naming none of the ids keeps its kind.
        assert_eq!(
            reclassify_stream_error(ErrorKind::QuotaExhausted, "error: quota", &ids),
            ErrorKind::QuotaExhausted
        );
    }

    #[test]
    fn validation_and_credit_guards_read_the_unmasked_text() {
        // m-a: a catch-all `*` wildcard lets a client pick `value`. Masking
        // first would turn "invalid value" into "invalid <model>", drop the
        // validation guard and let the quota wording below lock an account.
        let ids = ["value"];
        let msg = "Invalid value for 'model': value exceeds your quota";
        assert_eq!(
            classify_error_text_masking("error", msg, &ids),
            ErrorKind::Invalid
        );
        assert_eq!(
            reclassify_stream_error(
                classify_error_text("error", msg),
                &format!("error: {msg}"),
                &ids
            ),
            ErrorKind::Invalid
        );
        // The same for every validation phrase a name could mask.
        for (name, msg) in [
            ("parameter", "invalid parameter: quota"),
            ("field", "unknown field model, quota exceeded"),
            ("match", "pattern does not match; rate_limit"),
            (
                "inputs",
                "Extra inputs are not permitted: usage limit reached",
            ),
        ] {
            assert_eq!(
                classify_error_text_masking("error", msg, &[name]),
                ErrorKind::Invalid,
                "{name}: {msg}"
            );
        }
        // A validation code in the hint wins even when the name equals it.
        assert_eq!(
            classify_error_text_masking("invalid_value", "quota", &["invalid_value"]),
            ErrorKind::Invalid
        );
        // An explicit credit error still reads as credit with names masked.
        assert_eq!(
            classify_error_text_masking(
                "error",
                "Your credit balance is too low to access gpt-credit",
                &["gpt-credit"]
            ),
            ErrorKind::CreditExhausted
        );
        // A real limit with no validation wording still counts.
        assert_eq!(
            classify_error_text_masking("", "insufficient_quota on value", &ids),
            ErrorKind::QuotaExhausted
        );
    }

    #[test]
    fn account_model_unsupported_ignores_everything_else() {
        let other = json!({"detail": "The 'gpt-5.3-codex' model is not supported when using Codex with a ChatGPT account."});
        for body in [
            String::new(),
            "not json: The 'gpt-6.1-terra' model is not supported when using Codex with a ChatGPT account.".to_string(),
            // The real sentence, but for another model.
            other.to_string(),
            // The generic unknown-model error, with no subreason.
            json!({"error": {"message": "The model `gpt-nope` does not exist", "type": "invalid_request_error", "code": "model_not_found"}}).to_string(),
            // The catalog string only inside a message.
            json!({"error": {"message": "subreason: model_not_in_accessible_catalog", "type": "invalid_request_error"}}).to_string(),
            json!({"detail": "model_not_in_accessible_catalog"}).to_string(),
            // A subreason that is not the catalog one.
            json!({"error": {"subreason": "something_else"}}).to_string(),
            // Echoed request values in validation errors.
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "messages.0.content.0: Input tag 'requires a paid plan' found using 'type' does not match any of the expected tags"}}).to_string(),
            json!({"error": {"message": "Invalid value: 'The 'gpt-6.1-terra' model is not supported when using Codex with a ChatGPT account'. Supported values are: 'low', 'high'.", "type": "invalid_request_error", "param": "reasoning.effort"}}).to_string(),
            json!({"error": {"message": "Invalid parameter: temperature", "type": "invalid_request_error"}}).to_string(),
            json!({"error": {"code": "context_length_exceeded", "message": "maximum context length"}}).to_string(),
            json!({"error": {"message": "Invalid assistant tool calls"}}).to_string(),
            // Feature-level or generic plan phrases are no longer recognised.
            json!({"error": {"message": "This model is not available on your plan"}}).to_string(),
            json!({"error": {"message": "Access to this model requires a paid plan"}}).to_string(),
        ] {
            assert_eq!(account_model_unsupported(&body, TERRA), None, "{body}");
        }
    }

    #[test]
    fn media_sources_debug_without_bytes_paths_or_queries() {
        let b = MediaSource::Base64 {
            media_type: "application/pdf".into(),
            data: "JVBERi0xLjcK".into(),
        };
        let d = format!("{b:?}");
        assert!(
            d.contains("application/pdf") && d.contains("bytes: 9"),
            "{d}"
        );
        assert!(!d.contains("JVBER"), "{d}");
        let u = MediaSource::Url {
            url: "https://user:pw@bucket.example.com/private/a.pdf?X-Amz-Signature=deadbeef#f"
                .into(),
        };
        let d = format!("{u:?}");
        assert!(d.contains("https://bucket.example.com"), "{d}");
        for leak in ["private", "a.pdf", "X-Amz", "deadbeef", "pw", "user"] {
            assert!(!d.contains(leak), "{leak} in {d}");
        }
        let f = MediaSource::ProviderFile {
            provider: FileProvider::Openai,
            id: "file-1".into(),
        };
        assert!(format!("{f:?}").contains("file-1"));
        // A whole part (and request) inherits the redaction.
        let part = ContentPart::Media {
            kind: MediaKind::Pdf,
            source: b,
            filename: Some("a.pdf".into()),
        };
        assert!(!format!("{part:?}").contains("JVBER"));
    }

    #[test]
    fn media_sniff_table() {
        let t = sniff_media_type;
        assert_eq!(t(b"%PDF-1.7\n"), Some("application/pdf"));
        let mut late = vec![b' '; 600];
        late.extend_from_slice(b"%PDF-1.4");
        assert_eq!(t(&late), Some("application/pdf"));
        assert_eq!(t(b"RIFF\x24\0\0\0WAVEfmt "), Some("audio/wav"));
        assert_eq!(t(b"RIFF\x24\0\0\0AVI LIST"), Some("video/x-msvideo"));
        assert_eq!(t(b"ID3\x04\0\0\0\0"), Some("audio/mpeg"));
        assert_eq!(t(&[0xff, 0xfb, 0x90, 0x64]), Some("audio/mpeg"));
        assert_eq!(t(&[0xff, 0xf3, 0x90, 0x64]), Some("audio/mpeg"));
        assert_eq!(t(&[0xff, 0xf1, 0x50, 0x80]), Some("audio/aac"));
        assert_eq!(t(&[0xff, 0xf9, 0x50, 0x80]), Some("audio/aac"));
        // A JPEG's `FF D8 FF` is an image, never an MPEG audio frame.
        assert_eq!(t(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        // Reserved version or layer bits are no frame.
        assert_eq!(t(&[0xff, 0xe9, 0x90, 0x64]), None);
        assert_eq!(t(&[0xff, 0xe0, 0x90, 0x64]), None);
        assert_eq!(t(b"fLaC\0\0\0\x22"), Some("audio/flac"));
        assert_eq!(t(b"OggS\0\x02\0\0"), Some("audio/ogg"));
        assert_eq!(t(b"FORM\0\0\0\x10AIFFCOMM"), Some("audio/aiff"));
        let ftyp = |brand: &[u8]| {
            let mut v = b"\0\0\0\x18ftyp".to_vec();
            v.extend_from_slice(brand);
            v.extend_from_slice(b"\0\0\0\0");
            v
        };
        assert_eq!(t(&ftyp(b"M4A ")), Some("audio/mp4"));
        assert_eq!(t(&ftyp(b"isom")), Some("video/mp4"));
        assert_eq!(t(&ftyp(b"mp42")), Some("video/mp4"));
        assert_eq!(t(&ftyp(b"qt  ")), Some("video/quicktime"));
        assert_eq!(t(&ftyp(b"3gp5")), Some("video/3gpp"));
        assert_eq!(t(&ftyp(b"3g2a")), Some("video/3gpp2"));
        // HEIF/AVIF image brands keep winning.
        assert_eq!(t(&ftyp(b"heic")), Some("image/heic"));
        assert_eq!(t(&ftyp(b"avif")), Some("image/avif"));
        assert_eq!(t(&ftyp(b"zzzz")), None);
        assert_eq!(
            t(b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01webm"),
            Some("video/webm")
        );
        assert_eq!(
            t(b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\x82\x88matroska"),
            Some("video/x-matroska")
        );
        assert_eq!(t(&[0, 0, 1, 0xba, 0x44]), Some("video/mpeg"));
        assert_eq!(t(b"<html>"), None);
        assert_eq!(t(b"plain words"), None);
    }
}
