//! SSRF-safe remote media prefetch (URL -> base64) for upstreams that cannot
//! fetch remote images, PDFs, audio, video or files themselves.
//!
//! Every fetch is vetted (http/https, public destinations only, the
//! connection pinned to the vetted address, no redirects, no proxy) and
//! bounded. Fetched bytes must be of the kind the part claims
//! ([`media_type_for`]); markup never passes. Errors never carry the URL
//! (a presigned query must never reach a log, an error row or a client).

use base64::Engine;
use futures::StreamExt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use thiserror::Error;
use url::Url;

use crate::canonical::{
    CanonicalRequest, ImageSource, MediaKind, MediaSource, normalize_media_type, sniff_image_type,
    sniff_media_type,
};

#[derive(Debug, Error, PartialEq)]
pub enum PrefetchError {
    #[error("scheme `{0}` is not allowed (http/https only)")]
    Scheme(String),
    #[error("destination {0} is a private, loopback or link-local address")]
    PrivateAddress(String),
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    #[error("dns resolution failed for {0}")]
    Dns(String),
    #[error("image exceeds {0} bytes")]
    TooLarge(usize),
    #[error("request has more than {0} remote images")]
    TooManyImages(usize),
    #[error("remote images exceed {0} bytes in total")]
    TotalTooLarge(usize),
    #[error("fetch failed: {0}")]
    Fetch(String),
    #[error("response is not an image ({0})")]
    NotAnImage(String),
    #[error("request has more than {0} remote media parts")]
    TooManyParts(usize),
    #[error("response is not {expected} ({got})")]
    NotMedia { expected: &'static str, got: String },
    #[error("media exceeds {0} bytes")]
    MediaTooLarge(usize),
    #[error("inline media exceed {0} bytes in total")]
    MediaTotalTooLarge(u64),
}

impl PrefetchError {
    /// Whether this is a size limit (a 413 for media), not a bad part.
    pub fn is_too_large(&self) -> bool {
        matches!(
            self,
            PrefetchError::MediaTooLarge(_) | PrefetchError::MediaTotalTooLarge(_)
        )
    }
}

/// A fetch error without the URL: a presigned query (`X-Amz-Signature`,
/// `X-Goog-Signature`) must never reach the error ledger or MCP.
fn fetch_error(e: reqwest::Error) -> PrefetchError {
    PrefetchError::Fetch(e.without_url().to_string())
}

/// Content types that say nothing about the body: the bytes decide.
fn is_generic_content_type(ct: &str) -> bool {
    matches!(
        ct,
        "" | "application/octet-stream" | "binary/octet-stream" | "application/binary"
    )
}

/// Bounded, SSRF-safe fetcher.
#[derive(Debug, Clone)]
pub struct MediaFetcher {
    /// Per-image byte cap.
    pub max_bytes: usize,
    /// Max remote parts (images and other media) fetched for one request.
    pub max_images: usize,
    /// Cap on the decoded bytes of all images fetched for one request.
    pub max_total_bytes: usize,
    /// Timeout of one image fetch.
    pub timeout: Duration,
    /// Per-part byte cap of other media (also never above the request's
    /// inline media cap).
    pub max_media_bytes: usize,
    /// Timeout of one non-image media fetch.
    pub media_timeout: Duration,
    /// Allow loopback/private destinations (tests and trusted local setups only).
    pub allow_private: bool,
}

/// The pre-W2 name of [`MediaFetcher`].
pub type ImageFetcher = MediaFetcher;

impl Default for MediaFetcher {
    fn default() -> Self {
        Self {
            max_bytes: 20 * 1024 * 1024,
            max_images: 16,
            max_total_bytes: 48 * 1024 * 1024,
            timeout: Duration::from_secs(15),
            max_media_bytes: 48 * 1024 * 1024,
            media_timeout: Duration::from_secs(60),
            allow_private: false,
        }
    }
}

/// What one request already fetched, by part index (`(message, part)` of
/// its one parse): failover attempts reuse it instead of fetching again.
#[derive(Debug, Default, Clone)]
pub struct PrefetchMemo {
    /// `(media type, base64, decoded length)` of each fetched part.
    parts: std::collections::HashMap<(usize, usize), (String, String, u64)>,
    /// Decoded bytes of every fetched image.
    image_bytes: usize,
    /// Decoded bytes of the fetched parts the current attempt inlines
    /// (fetched now or reused): a part an attempt sends as a URL is not
    /// counted, even when an earlier attempt fetched it.
    attempt_bytes: u64,
}

impl PrefetchMemo {
    /// How many remote parts were fetched.
    pub fn fetched(&self) -> usize {
        self.parts.len()
    }

    /// Start counting a new attempt's inlined bytes ([`Self::attempt_bytes`]).
    pub fn begin_attempt(&mut self) {
        self.attempt_bytes = 0;
    }

    /// Decoded bytes of the fetched parts this attempt inlined so far.
    pub fn attempt_bytes(&self) -> u64 {
        self.attempt_bytes
    }

    /// A memoized part, counted as inlined by this attempt.
    fn reuse(&mut self, at: (usize, usize)) -> Option<(String, String)> {
        let (media_type, data, len) = self.parts.get(&at).cloned()?;
        self.attempt_bytes = self.attempt_bytes.saturating_add(len);
        Some((media_type, data))
    }

    /// Keep a freshly fetched part (inlined by this attempt): its base64.
    fn keep(&mut self, at: (usize, usize), media_type: &str, body: Vec<u8>) -> String {
        let len = body.len() as u64;
        let data = base64::engine::general_purpose::STANDARD.encode(body);
        self.attempt_bytes = self.attempt_bytes.saturating_add(len);
        self.parts
            .insert(at, (media_type.to_string(), data.clone(), len));
        data
    }
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let seg = v6.segments();
            // Embedded IPv4 forms are judged by the IPv4 address they reach.
            // NAT64 well-known prefix 64:ff9b::/96 (and local-use 64:ff9b:1::/48).
            if seg[0] == 0x0064 && seg[1] == 0xff9b {
                if seg[2..6] == [0, 0, 0, 0] {
                    return is_public_v4(Ipv4Addr::new(
                        (seg[6] >> 8) as u8,
                        seg[6] as u8,
                        (seg[7] >> 8) as u8,
                        seg[7] as u8,
                    ));
                }
                return false;
            }
            // 6to4 2002::/16 carries an IPv4 address in bits 16..48.
            if seg[0] == 0x2002 {
                return is_public_v4(Ipv4Addr::new(
                    (seg[1] >> 8) as u8,
                    seg[1] as u8,
                    (seg[2] >> 8) as u8,
                    seg[2] as u8,
                ));
            }
            // Deprecated IPv4-compatible ::a.b.c.d.
            if seg[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_loopback() && !v6.is_unspecified() {
                return is_public_v4(Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                ));
            }
            let seg0 = seg[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (seg0 & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
                || (seg0 == 0x2001 && seg[1] == 0x0db8) // documentation
                || (seg0 == 0x2001 && seg[1] == 0x0000) // Teredo 2001::/32
                || (seg0 == 0x0100 && seg[1..4] == [0, 0, 0])) // discard 100::/64
                && v6 != Ipv6Addr::UNSPECIFIED
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || o[0] >= 240)
}

impl MediaFetcher {
    /// Validate scheme and destination, returning the vetted socket address.
    pub async fn vet(&self, raw: &str) -> Result<(Url, SocketAddr), PrefetchError> {
        let url = Url::parse(raw).map_err(|e| PrefetchError::InvalidUrl(e.to_string()))?;
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(PrefetchError::Scheme(other.to_string())),
        }
        let host = url
            .host_str()
            .ok_or_else(|| PrefetchError::InvalidUrl("missing host".into()))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| PrefetchError::Dns(host.clone()))?
                .collect(),
        };
        if addrs.is_empty() {
            return Err(PrefetchError::Dns(host));
        }
        if !self.allow_private
            && let Some(bad) = addrs.iter().find(|a| !is_public_ip(a.ip()))
        {
            return Err(PrefetchError::PrivateAddress(bad.ip().to_string()));
        }
        Ok((url, addrs[0]))
    }

    /// Fetch at most `limit` bytes for a part of `expected` kind:
    /// `(media_type, bytes)`, typed by [`media_type_for`].
    pub async fn fetch_media(
        &self,
        raw: &str,
        expected: MediaKind,
        limit: usize,
    ) -> Result<(String, Vec<u8>), PrefetchError> {
        let (content_type, body) = self.get_bounded(raw, limit, self.media_timeout).await?;
        Ok((media_type_for(expected, &content_type, &body)?, body))
    }

    /// GET `raw` (vetted), reading at most `limit` bytes:
    /// `(normalized content type, body)`.
    async fn get_bounded(
        &self,
        raw: &str,
        limit: usize,
        timeout: Duration,
    ) -> Result<(String, Vec<u8>), PrefetchError> {
        let (url, addr) = self.vet(raw).await?;
        let host = url.host_str().unwrap_or_default().to_string();
        let client = reqwest::Client::builder()
            .resolve(&host, addr)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(fetch_error)?;
        let resp = client.get(url).send().await.map_err(fetch_error)?;
        if !resp.status().is_success() {
            return Err(PrefetchError::Fetch(format!("status {}", resp.status())));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(normalize_media_type)
            .unwrap_or_default();
        if resp.content_length().is_some_and(|l| l > limit as u64) {
            return Err(PrefetchError::MediaTooLarge(limit));
        }
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(fetch_error)?;
            if body.len() + chunk.len() > limit {
                return Err(PrefetchError::MediaTooLarge(limit));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((content_type, body))
    }

    /// Inline every remote image URL in the request, reusing what `memo`
    /// already holds (see [`Self::inline_images`]); what is fetched is
    /// added to it.
    pub async fn inline_images_memo(
        &self,
        req: &mut CanonicalRequest,
        memo: &mut PrefetchMemo,
    ) -> Result<usize, PrefetchError> {
        let mut n = 0;
        for (at, src) in req.indexed_images_mut() {
            let ImageSource::Url { url } = src else {
                continue;
            };
            let parsed = ImageSource::from_url(url);
            if matches!(parsed, ImageSource::Base64 { .. }) {
                *src = parsed;
                continue;
            }
            if let Some((media_type, data)) = memo.reuse(at) {
                *src = ImageSource::Base64 { media_type, data };
                n += 1;
                continue;
            }
            let u = url.trim();
            if u.is_empty() {
                return Err(PrefetchError::InvalidUrl("empty image url".into()));
            }
            if u.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
                return Err(PrefetchError::InvalidUrl(
                    "data URL is not base64 or not an image".into(),
                ));
            }
            if memo.fetched() >= self.max_images {
                return Err(PrefetchError::TooManyImages(self.max_images));
            }
            let left = self.max_total_bytes.saturating_sub(memo.image_bytes);
            if left == 0 {
                return Err(PrefetchError::TotalTooLarge(self.max_total_bytes));
            }
            let limit = self.max_bytes.min(left);
            let (media_type, body) = match self.fetch(u, limit).await {
                Err(PrefetchError::TooLarge(_)) if limit < self.max_bytes => {
                    return Err(PrefetchError::TotalTooLarge(self.max_total_bytes));
                }
                r => r?,
            };
            memo.image_bytes += body.len();
            let data = memo.keep(at, &media_type, body);
            *src = ImageSource::Base64 { media_type, data };
            n += 1;
        }
        Ok(n)
    }

    /// Fetch every remote media part `want` names (by kind) to inline
    /// bytes, reusing what `memo` already holds. `inline_cap` is the
    /// request's inline media cap and `inline_bytes` what the body already
    /// holds inline (with what this attempt inlined so far,
    /// [`PrefetchMemo::attempt_bytes`]): a part over
    /// `min(max_media_bytes, inline_cap)`, or a fetch that takes the total
    /// over `inline_cap`, is a size error
    /// ([`PrefetchError::is_too_large`]). At most `max_images` remote parts
    /// per request, images included.
    pub async fn inline_media(
        &self,
        req: &mut CanonicalRequest,
        memo: &mut PrefetchMemo,
        want: impl Fn(MediaKind) -> bool,
        inline_cap: u64,
        inline_bytes: u64,
    ) -> Result<usize, PrefetchError> {
        let part_cap = (self.max_media_bytes as u64).min(inline_cap);
        let mut n = 0;
        for (at, kind, src) in req.media_mut() {
            let MediaSource::Url { url } = src else {
                continue;
            };
            if !want(kind) {
                continue;
            }
            if let Some((media_type, data)) = memo.reuse(at) {
                *src = MediaSource::Base64 { media_type, data };
                n += 1;
                continue;
            }
            let u = url.trim();
            if u.is_empty() || u.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
                return Err(PrefetchError::InvalidUrl(
                    "media URL is empty or an unusable data URL".into(),
                ));
            }
            if memo.fetched() >= self.max_images {
                return Err(PrefetchError::TooManyParts(self.max_images));
            }
            let total = inline_bytes.saturating_add(memo.attempt_bytes());
            let left = inline_cap.saturating_sub(total);
            if left == 0 {
                return Err(PrefetchError::MediaTotalTooLarge(inline_cap));
            }
            let limit = part_cap.min(left);
            let (media_type, body) = match self.fetch_media(u, kind, limit as usize).await {
                Err(PrefetchError::MediaTooLarge(_)) if limit < part_cap => {
                    return Err(PrefetchError::MediaTotalTooLarge(inline_cap));
                }
                r => r?,
            };
            let data = memo.keep(at, &media_type, body);
            *src = MediaSource::Base64 { media_type, data };
            n += 1;
        }
        Ok(n)
    }

    /// Fetch an image and return `(media_type, base64)`.
    pub async fn fetch_base64(&self, raw: &str) -> Result<(String, String), PrefetchError> {
        let (media_type, body) = self.fetch(raw, self.max_bytes).await?;
        Ok((
            media_type,
            base64::engine::general_purpose::STANDARD.encode(body),
        ))
    }

    /// Fetch at most `limit` bytes of an image: `(media_type, bytes)`. See
    /// [`image_media_type`] for how the type is decided; anything that is not
    /// an image (an HTML login page, JSON, SVG) is refused.
    async fn fetch(&self, raw: &str, limit: usize) -> Result<(String, Vec<u8>), PrefetchError> {
        let (url, addr) = self.vet(raw).await?;
        let host = url.host_str().unwrap_or_default().to_string();
        // Pin the connection to the vetted address so DNS cannot be rebound in between.
        let client = reqwest::Client::builder()
            .resolve(&host, addr)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .build()
            .map_err(fetch_error)?;
        let resp = client.get(url).send().await.map_err(fetch_error)?;
        if !resp.status().is_success() {
            return Err(PrefetchError::Fetch(format!("status {}", resp.status())));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(normalize_media_type)
            .unwrap_or_default();
        // SVG is markup no upstream takes as an image.
        if content_type == "image/svg+xml" {
            return Err(PrefetchError::NotAnImage(content_type));
        }
        // Under a specific non-image type (`text/plain`, `text/html`, JSON)
        // only the first bytes can still make it an image: they are read and
        // sniffed before the size is checked, and anything else is refused
        // as soon as they are in.
        let mut sniff_head =
            !content_type.starts_with("image/") && !is_generic_content_type(&content_type);
        if !sniff_head && resp.content_length().is_some_and(|l| l > limit as u64) {
            return Err(PrefetchError::TooLarge(limit));
        }
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(fetch_error)?;
            if sniff_head && body.len() + chunk.len() >= SNIFF_LEN {
                let mut head = body.clone();
                head.extend_from_slice(&chunk[..SNIFF_LEN - body.len()]);
                if sniff_image_type(&head).is_none() {
                    return Err(PrefetchError::NotAnImage(content_type));
                }
                sniff_head = false;
            }
            if body.len() + chunk.len() > limit {
                return Err(PrefetchError::TooLarge(limit));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((image_media_type(content_type, &body)?, body))
    }

    /// Inline every remote image URL in the request. Base64 `data:` URLs are
    /// decoded in place (see [`ImageSource::from_url`]); any other `data:`
    /// URL, an empty URL or a relative one is refused. Each fetch reads no more than what is left of
    /// `max_total_bytes`.
    pub async fn inline_images(&self, req: &mut CanonicalRequest) -> Result<usize, PrefetchError> {
        self.inline_images_memo(req, &mut PrefetchMemo::default())
            .await
    }
}

/// How many leading bytes [`sniff_image_type`] needs to decide.
const SNIFF_LEN: usize = 12;

/// The media type of fetched image `body` under the response's (normalized)
/// `content_type`: the type the bytes identify (PNG, JPEG, GIF, WebP, AVIF or
/// HEIC/HEIF) wins, under any header; otherwise an `image/*` header is kept
/// (other formats an upstream may take), unless the body is markup. Any other
/// header (missing, generic or not an image) with bytes of no known type is
/// refused.
fn image_media_type(content_type: String, body: &[u8]) -> Result<String, PrefetchError> {
    if let Some(t) = sniff_image_type(body) {
        return Ok(t.to_string());
    }
    if content_type.starts_with("image/") && !is_markup(body) {
        return Ok(content_type);
    }
    Err(PrefetchError::NotAnImage(if content_type.is_empty() {
        "no content type".into()
    } else {
        content_type
    }))
}

/// Whether fetched bytes are markup (HTML, SVG, XML): a leading `<` after
/// any UTF-8 byte order mark and whitespace.
fn is_markup(body: &[u8]) -> bool {
    body.strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(body)
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'<')
}

/// The media type of fetched `body` for a part of `expected` kind, under
/// the response's (normalized) `content_type`:
///
/// - markup (a leading `<`, after any UTF-8 BOM and whitespace) and SVG
///   are always refused;
/// - the type the bytes identify ([`sniff_media_type`]) wins over any
///   header, and must be of the expected kind (a `file` takes any);
/// - bytes of no known type keep a header of the expected kind (a `file`
///   keeps any specific header, else `application/octet-stream`); a
///   generic or other header is refused for a PDF, audio or video part.
pub fn media_type_for(
    expected: MediaKind,
    content_type: &str,
    body: &[u8],
) -> Result<String, PrefetchError> {
    use pill_router_core::Modality;
    let refuse = |got: &str| PrefetchError::NotMedia {
        expected: expected.as_str(),
        got: if got.is_empty() {
            "no content type".into()
        } else {
            got.to_string()
        },
    };
    if is_markup(body) || content_type == "image/svg+xml" {
        return Err(refuse(content_type));
    }
    let kind_of = |t: &str| MediaKind::of(Modality::from_mime(t));
    if let Some(t) = sniff_media_type(body) {
        let image = Modality::from_mime(t) == Modality::Image;
        return if expected == MediaKind::File || (!image && kind_of(t) == expected) {
            Ok(t.to_string())
        } else {
            Err(refuse(t))
        };
    }
    if expected == MediaKind::File {
        return Ok(if is_generic_content_type(content_type) {
            "application/octet-stream".into()
        } else {
            content_type.to_string()
        });
    }
    if !is_generic_content_type(content_type)
        && Modality::from_mime(content_type) != Modality::Image
        && kind_of(content_type) == expected
    {
        return Ok(content_type.to_string());
    }
    Err(refuse(content_type))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonMessage, ContentPart, Role};

    #[test]
    fn embedded_ipv4_forms_follow_the_ipv4_verdict() {
        let p = |s: &str| is_public_ip(s.parse().unwrap());
        assert!(!p("64:ff9b::a9fe:a9fe"));
        assert!(p("64:ff9b::808:808"));
        assert!(!p("64:ff9b:1::1"));
        assert!(!p("2002:0a00:0001::1"));
        assert!(p("2002:0808:0808::1"));
        assert!(!p("fec0::1"));
        assert!(!p("::ffff:10.0.0.1"));
        assert!(!p("::10.0.0.1"));
        assert!(p("2606:4700::1111"));
    }

    #[test]
    fn known_image_bytes_decide_the_type_and_markup_is_never_an_image() {
        let png = b"\x89PNG\r\n\x1a\n\0\0".as_slice();
        let t = |ct: &str, body: &[u8]| image_media_type(ct.to_string(), body);
        // The bytes win over the header, generic or wrong.
        assert_eq!(t("image/jpeg", png), Ok("image/png".into()));
        assert_eq!(t("", png), Ok("image/png".into()));
        assert_eq!(t("application/octet-stream", png), Ok("image/png".into()));
        assert_eq!(t("text/plain", png), Ok("image/png".into()));
        assert_eq!(
            t("text/plain", b"plain words"),
            Err(PrefetchError::NotAnImage("text/plain".into()))
        );
        // Bytes of no known type keep an `image/*` header ...
        assert_eq!(t("image/avif", b"\0\0\0 ftypavif"), Ok("image/avif".into()));
        // ... unless they are markup, under any header.
        for body in [
            b"<!doctype html>".as_slice(),
            b"  \n<svg/>",
            b"<?xml?>",
            b"\xEF\xBB\xBF<svg/>",
            b"\xEF\xBB\xBF \n<html>",
        ] {
            assert_eq!(
                t("image/png", body),
                Err(PrefetchError::NotAnImage("image/png".into()))
            );
        }
        assert_eq!(
            t("", b"plain words"),
            Err(PrefetchError::NotAnImage("no content type".into()))
        );
    }

    #[test]
    fn fetched_media_must_be_of_the_expected_kind() {
        let t = |k: MediaKind, ct: &str, body: &[u8]| media_type_for(k, ct, body);
        let pdf = b"%PDF-1.7\n".as_slice();
        let wav = b"RIFF\x24\0\0\0WAVEfmt ".as_slice();
        let png = b"\x89PNG\r\n\x1a\n\0\0".as_slice();
        // The sniffed type wins over any header.
        assert_eq!(
            t(MediaKind::Pdf, "application/octet-stream", pdf),
            Ok("application/pdf".into())
        );
        assert_eq!(
            t(MediaKind::Pdf, "text/plain", pdf),
            Ok("application/pdf".into())
        );
        assert_eq!(t(MediaKind::Audio, "", wav), Ok("audio/wav".into()));
        // Bytes of another kind are refused, an image included.
        assert!(matches!(
            t(MediaKind::Pdf, "application/pdf", wav),
            Err(PrefetchError::NotMedia { .. })
        ));
        assert!(matches!(
            t(MediaKind::Audio, "audio/wav", png),
            Err(PrefetchError::NotMedia { .. })
        ));
        // Unknown bytes keep a header of the expected kind only.
        assert_eq!(
            t(MediaKind::Audio, "audio/opus", b"\x01\x02opus"),
            Ok("audio/opus".into())
        );
        assert!(t(MediaKind::Audio, "application/octet-stream", b"\x01\x02").is_err());
        assert!(t(MediaKind::Video, "audio/ogg", b"\x01\x02").is_err());
        // Markup and SVG never pass, whatever the header or kind, a UTF-8
        // byte order mark before the markup included.
        for k in MediaKind::ALL {
            for body in [
                b"  <html>login</html>".as_slice(),
                b"\xEF\xBB\xBF<html>login</html>",
                b"\xEF\xBB\xBF\r\n <!doctype html>",
            ] {
                assert!(t(k, "application/pdf", body).is_err(), "{k:?} {body:?}");
            }
            assert!(t(k, "image/svg+xml", b"\x01").is_err(), "{k:?}");
        }
        // A file takes any other bytes, typed by sniff, header or generic.
        assert_eq!(t(MediaKind::File, "", png), Ok("image/png".into()));
        assert_eq!(
            t(MediaKind::File, "application/zip", b"PK\x03\x04"),
            Ok("application/zip".into())
        );
        assert_eq!(
            t(MediaKind::File, "", b"PK\x03\x04"),
            Ok("application/octet-stream".into())
        );
        // The error names the kind, never the URL.
        assert_eq!(
            t(MediaKind::Pdf, "", b"\x01").unwrap_err().to_string(),
            "response is not pdf (no content type)"
        );
    }

    #[tokio::test]
    async fn media_prefetch_refuses_unusable_urls_and_counts_parts_with_images() {
        let f = MediaFetcher {
            max_images: 1,
            ..Default::default()
        };
        let media = |url: &str| CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    ContentPart::Image {
                        source: ImageSource::Url {
                            url: "http://198.51.100.1/a.png".into(),
                        },
                    },
                    ContentPart::Media {
                        kind: MediaKind::Pdf,
                        source: MediaSource::Url { url: url.into() },
                        filename: None,
                    },
                ],
            }],
            ..Default::default()
        };
        let mut memo = PrefetchMemo::default();
        // An unwanted kind is never touched.
        assert_eq!(
            f.inline_media(&mut media(""), &mut memo, |_| false, 1 << 20, 0)
                .await,
            Ok(0)
        );
        assert!(matches!(
            f.inline_media(&mut media(" "), &mut memo, |_| true, 1 << 20, 0)
                .await,
            Err(PrefetchError::InvalidUrl(_))
        ));
        // One remote part already fetched (the image, memoized): the media
        // part would be the second of at most one.
        memo.parts
            .insert((0, 0), ("image/png".into(), "AAAA".into(), 3));
        assert_eq!(
            f.inline_media(
                &mut media("http://198.51.100.1/a.pdf"),
                &mut memo,
                |_| true,
                1 << 20,
                0
            )
            .await,
            Err(PrefetchError::TooManyParts(1))
        );
        // Inline media already at the cap: a size error before any fetch.
        let mut memo = PrefetchMemo::default();
        let r = f
            .inline_media(
                &mut media("http://198.51.100.1/a.pdf"),
                &mut memo,
                |_| true,
                100,
                100,
            )
            .await;
        assert!(r.as_ref().is_err_and(PrefetchError::is_too_large), "{r:?}");
    }

    /// Only what this attempt inlines counts toward the inline cap: a part
    /// an earlier attempt fetched but this one sends as a URL does not.
    #[tokio::test]
    async fn the_inline_cap_counts_only_what_this_attempt_inlines() {
        let f = MediaFetcher::default();
        let req = || CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    ContentPart::Media {
                        kind: MediaKind::Video,
                        source: MediaSource::Url {
                            url: "http://198.51.100.1/v.mp4".into(),
                        },
                        filename: None,
                    },
                    ContentPart::Media {
                        kind: MediaKind::Pdf,
                        source: MediaSource::Url {
                            url: "http://198.51.100.1/a.pdf".into(),
                        },
                        filename: None,
                    },
                ],
            }],
            ..Default::default()
        };
        // An earlier attempt fetched the video (90 bytes).
        let mut memo = PrefetchMemo::default();
        memo.parts
            .insert((0, 0), ("video/mp4".into(), "AAAA".into(), 90));
        // This attempt sends the video as a URL and fetches only the PDF:
        // 20 inline + 0 inlined so far leaves room under a 100-byte cap, so
        // the fetch is tried (and refused for its address, not its size).
        memo.begin_attempt();
        let r = f
            .inline_media(&mut req(), &mut memo, |k| k == MediaKind::Pdf, 100, 20)
            .await;
        assert!(matches!(r, Err(PrefetchError::PrivateAddress(_))), "{r:?}");
        assert_eq!(memo.attempt_bytes(), 0);
        // An attempt that inlines the video counts it (reused, no fetch).
        memo.begin_attempt();
        assert_eq!(
            f.inline_media(&mut req(), &mut memo, |k| k == MediaKind::Video, 100, 20)
                .await,
            Ok(1)
        );
        assert_eq!(memo.attempt_bytes(), 90);
        // A fresh attempt that inlines both counts the reused video once:
        // 20 inline + 90 leaves room under a 200-byte cap, so the PDF fetch
        // is tried (and refused for its address, not its size) ...
        memo.begin_attempt();
        let r = f
            .inline_media(&mut req(), &mut memo, |_| true, 200, 20)
            .await;
        assert!(matches!(r, Err(PrefetchError::PrivateAddress(_))), "{r:?}");
        assert_eq!(memo.attempt_bytes(), 90);
        // ... while under a 100-byte cap the same 110 bytes leave no room
        // for the PDF: a size error, before any fetch.
        memo.begin_attempt();
        let r = f
            .inline_media(&mut req(), &mut memo, |_| true, 100, 20)
            .await;
        assert!(r.as_ref().is_err_and(PrefetchError::is_too_large), "{r:?}");
        assert_eq!(memo.attempt_bytes(), 90);
    }

    fn one_image(url: &str) -> CanonicalRequest {
        CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![ContentPart::Image {
                    source: ImageSource::Url { url: url.into() },
                }],
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unfetchable_urls_get_a_clear_error_before_any_network_access() {
        let f = ImageFetcher::default();
        for (url, want) in [
            ("", PrefetchError::InvalidUrl("empty image url".into())),
            ("   ", PrefetchError::InvalidUrl("empty image url".into())),
            (
                "data:image/svg+xml,<svg/>",
                PrefetchError::InvalidUrl("data URL is not base64 or not an image".into()),
            ),
        ] {
            assert_eq!(
                f.inline_images(&mut one_image(url)).await,
                Err(want),
                "{url:?}"
            );
        }
        for url in ["/img/cat.png", "cat.png", "//example.com/cat.png"] {
            let r = f.inline_images(&mut one_image(url)).await;
            assert!(
                matches!(r, Err(PrefetchError::InvalidUrl(_))),
                "{url}: {r:?}"
            );
        }
    }

    #[tokio::test]
    async fn too_many_remote_images_rejected_before_fetching() {
        let f = ImageFetcher {
            max_images: 2,
            ..Default::default()
        };
        let img = |u: &str| ContentPart::Image {
            source: ImageSource::Url { url: u.into() },
        };
        let mut req = CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    img("data:image/png;base64,AAAA"),
                    img("http://198.51.100.1/a.png"),
                    img("http://198.51.100.1/b.png"),
                    img("http://198.51.100.1/c.png"),
                ],
            }],
            ..Default::default()
        };
        // The documentation range is refused, so the first fetch errors; with a
        // tiny cap the count check must trip before any network access.
        let f0 = ImageFetcher { max_images: 0, ..f };
        assert_eq!(
            f0.inline_images(&mut req).await,
            Err(PrefetchError::TooManyImages(0))
        );
    }
}
