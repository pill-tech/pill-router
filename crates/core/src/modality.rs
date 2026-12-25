//! Input modalities: what a request carries and what a target is verified
//! to take.
//!
//! Deny by default: a target serves a non-image modality only when the
//! config says so ([`verified`]). Text always passes, and images keep their
//! legacy behaviour (allowed) unless the config lists modalities without
//! `image`.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::catalog::glob_match;
use crate::config::RouterConfig;
use crate::provider::SubscriptionProvider;

/// One input modality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Pdf,
    Audio,
    Video,
    /// A file whose kind is not known (an unknown MIME type or a bare file id).
    File,
}

impl Modality {
    pub const ALL: [Modality; 6] = [
        Modality::Text,
        Modality::Image,
        Modality::Pdf,
        Modality::Audio,
        Modality::Video,
        Modality::File,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Modality::Text => "text",
            Modality::Image => "image",
            Modality::Pdf => "pdf",
            Modality::Audio => "audio",
            Modality::Video => "video",
            Modality::File => "file",
        }
    }

    const fn bit(self) -> u8 {
        1 << (self as u8)
    }

    /// The media modality of a MIME type: `image/*`, `application/pdf`,
    /// `audio/*`, `video/*`, anything else a [`Modality::File`]. Parameters
    /// (`; charset=...`) and case are ignored.
    pub fn from_mime(mime: &str) -> Modality {
        let m = mime
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if m.starts_with("image/") {
            Modality::Image
        } else if m == "application/pdf" {
            Modality::Pdf
        } else if m.starts_with("audio/") {
            Modality::Audio
        } else if m.starts_with("video/") {
            Modality::Video
        } else {
            Modality::File
        }
    }

    /// The media modality a file name's extension implies, when it is a
    /// well-known one.
    pub fn from_filename(name: &str) -> Option<Modality> {
        let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
        Some(match ext.as_str() {
            "pdf" => Modality::Pdf,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "heif" => Modality::Image,
            "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "opus" | "aiff" => {
                Modality::Audio
            }
            "mp4" | "mov" | "webm" | "mkv" | "avi" | "mpeg" | "mpg" | "3gp" | "m4v" => {
                Modality::Video
            }
            _ => return None,
        })
    }
}

impl std::fmt::Display for Modality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of [`Modality`] values (a bit set; iterates in canonical order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ModalitySet(u8);

impl ModalitySet {
    pub const EMPTY: ModalitySet = ModalitySet(0);
    /// Text and images: what every target takes without any verification.
    pub const LEGACY: ModalitySet = ModalitySet(Modality::Text.bit() | Modality::Image.bit());
    pub const TEXT: ModalitySet = ModalitySet(Modality::Text.bit());

    pub fn of(items: &[Modality]) -> Self {
        let mut s = Self::EMPTY;
        for m in items {
            s.insert(*m);
        }
        s
    }

    pub fn insert(&mut self, m: Modality) {
        self.0 |= m.bit();
    }

    #[must_use]
    pub fn with(mut self, m: Modality) -> Self {
        self.insert(m);
        self
    }

    pub fn contains(&self, m: Modality) -> bool {
        self.0 & m.bit() != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        ModalitySet(self.0 | other.0)
    }

    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        ModalitySet(self.0 & other.0)
    }

    #[must_use]
    pub fn minus(self, other: Self) -> Self {
        ModalitySet(self.0 & !other.0)
    }

    pub fn is_subset_of(&self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }

    /// The media kinds in the set (everything but text).
    #[must_use]
    pub fn media(self) -> Self {
        self.minus(Self::TEXT)
    }

    /// The media kinds beyond the legacy pair (no text, no image).
    #[must_use]
    pub fn non_image(self) -> Self {
        self.minus(Self::LEGACY)
    }

    pub fn iter(self) -> impl Iterator<Item = Modality> {
        Modality::ALL.into_iter().filter(move |m| self.contains(*m))
    }

    pub fn names(self) -> Vec<&'static str> {
        self.iter().map(|m| m.as_str()).collect()
    }
}

impl FromIterator<Modality> for ModalitySet {
    fn from_iter<I: IntoIterator<Item = Modality>>(iter: I) -> Self {
        let mut s = Self::EMPTY;
        for m in iter {
            s.insert(m);
        }
        s
    }
}

impl Serialize for ModalitySet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}

/// Where a verified modality set came from (`/v1/capabilities` `source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalitySource {
    /// An explicit `input_modalities` in the config.
    Config,
    /// A live probe result (not produced yet).
    Probe,
    /// Built-in behaviour: text and the legacy image handling.
    Static,
}

/// A target's verified input modalities for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verified {
    pub set: ModalitySet,
    pub source: ModalitySource,
}

/// How a subscription account is served: its HTTP OAuth transport or its
/// ACP harness. Each is verified on its own (`input_modalities` for HTTP
/// OAuth, `acp_input_modalities` for the harness).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubTransport {
    HttpOauth,
    Acp,
}

/// A route target, for [`verified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetRef<'a> {
    /// An API provider, by id.
    Api(&'a str),
    /// The subscription accounts of one provider, served over one transport.
    Subscription(SubscriptionProvider, SubTransport),
}

/// Model-glob keyed modality overrides (`input_modalities` tables).
pub type ModalityOverrides = BTreeMap<String, Vec<Modality>>;

/// The override for `model` in `map`: an exact (case-insensitive) key
/// first, else the longest matching glob (the first in key order on a tie).
pub fn override_for<'m>(map: &'m ModalityOverrides, model: &str) -> Option<&'m [Modality]> {
    if let Some((_, v)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(model)) {
        return Some(v);
    }
    let mut best: Option<(&String, &Vec<Modality>)> = None;
    for (k, v) in map {
        if glob_match(k, model) && best.is_none_or(|(b, _)| k.len() > b.len()) {
            best = Some((k, v));
        }
    }
    best.map(|(_, v)| v.as_slice())
}

/// What `target` is verified to take for canonical `model`: the target's
/// own model-glob override, else the explicit route's `input_modalities`,
/// else the legacy pair (text and images, [`ModalitySource::Static`]).
/// A configured set always includes text.
///
/// An ACP harness ([`SubTransport::Acp`]) is verified by its own
/// `[subscriptions.<p>.acp_input_modalities]` table. With no match there it
/// falls back to the W1 chain (the provider's `input_modalities` table,
/// else the route's list) cut to text and images: an unchanged W1 config
/// routes images to the harness exactly as W1 did, and that chain never
/// adds a kind (deny by default, per transport).
pub fn verified(cfg: &RouterConfig, target: TargetRef<'_>, model: &str) -> Verified {
    let config = |list: &[Modality], acp: bool| {
        let mut set = ModalitySet::of(list).with(Modality::Text);
        if acp {
            set = set.intersect(ModalitySet::LEGACY);
        }
        Verified {
            set,
            source: ModalitySource::Config,
        }
    };
    let acp = matches!(target, TargetRef::Subscription(_, SubTransport::Acp));
    let overrides = match target {
        TargetRef::Api(id) => cfg.api_provider(id).map(|p| &p.input_modalities),
        TargetRef::Subscription(p, transport) => {
            let s = cfg.subscriptions.get(&p);
            if transport == SubTransport::Acp
                && let Some(list) = s.and_then(|s| override_for(&s.acp_input_modalities, model))
            {
                return config(list, false);
            }
            s.map(|s| &s.input_modalities)
        }
    };
    if let Some(list) = overrides.and_then(|o| override_for(o, model)) {
        return config(list, acp);
    }
    let route = cfg
        .route(model)
        .filter(|r| r.model == model)
        .and_then(|r| r.input_modalities.as_deref());
    match route {
        Some(list) => config(list, acp),
        None => Verified {
            set: ModalitySet::LEGACY,
            source: ModalitySource::Static,
        },
    }
}

/// What an ACP harness advertised in `initialize.agentCapabilities.promptCapabilities`.
/// A hint only: it never enables routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromptCaps {
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
}

impl PromptCaps {
    /// The media kinds an ACP prompt can hold for a harness with these
    /// capabilities, beyond text and images: `audio` blocks need `audio`;
    /// `resource` blobs (PDF, video, other files) need `embeddedContext`.
    /// ACP forbids either block without its capability.
    pub fn prompt_media(&self) -> ModalitySet {
        let mut s = ModalitySet::EMPTY;
        if self.audio {
            s.insert(Modality::Audio);
        }
        if self.embedded_context {
            s = s
                .with(Modality::Pdf)
                .with(Modality::Video)
                .with(Modality::File);
        }
        s
    }

    /// The media modalities the harness claims to take.
    pub fn advertised(&self) -> ModalitySet {
        let mut s = ModalitySet::EMPTY;
        if self.image {
            s.insert(Modality::Image);
        }
        if self.audio {
            s.insert(Modality::Audio);
        }
        s
    }
}

/// The last [`PromptCaps`] each account's harness advertised (in memory).
#[derive(Debug, Default)]
pub struct PromptCapsBoard {
    map: RwLock<HashMap<String, PromptCaps>>,
}

impl PromptCapsBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, account_id: &str) -> Option<PromptCaps> {
        self.map.read().get(account_id).copied()
    }

    pub fn set(&self, account_id: impl Into<String>, caps: PromptCaps) {
        self.map.write().insert(account_id.into(), caps);
    }

    pub fn remove(&self, account_id: &str) {
        self.map.write().remove(account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_and_filename_classification() {
        assert_eq!(Modality::from_mime("application/pdf"), Modality::Pdf);
        assert_eq!(Modality::from_mime("Application/PDF; x=y"), Modality::Pdf);
        assert_eq!(Modality::from_mime("audio/wav"), Modality::Audio);
        assert_eq!(Modality::from_mime("video/mp4"), Modality::Video);
        assert_eq!(Modality::from_mime("image/png"), Modality::Image);
        assert_eq!(Modality::from_mime("text/plain"), Modality::File);
        assert_eq!(Modality::from_mime(""), Modality::File);
        assert_eq!(Modality::from_filename("a.PDF"), Some(Modality::Pdf));
        assert_eq!(Modality::from_filename("clip.mp4"), Some(Modality::Video));
        assert_eq!(Modality::from_filename("notes.txt"), None);
        assert_eq!(Modality::from_filename("noext"), None);
    }

    #[test]
    fn set_algebra_and_serialization() {
        let s = ModalitySet::of(&[Modality::Pdf, Modality::Text, Modality::Image]);
        assert_eq!(s.names(), vec!["text", "image", "pdf"]);
        assert_eq!(s.media().names(), vec!["image", "pdf"]);
        assert_eq!(s.non_image().names(), vec!["pdf"]);
        assert!(ModalitySet::LEGACY.is_subset_of(s));
        assert!(!s.is_subset_of(ModalitySet::LEGACY));
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"["text","image","pdf"]"#
        );
        assert!(ModalitySet::EMPTY.is_subset_of(ModalitySet::EMPTY));
    }

    #[test]
    fn overrides_prefer_exact_then_longest_glob() {
        let mut m = ModalityOverrides::new();
        m.insert("*".into(), vec![Modality::Text]);
        m.insert("claude-*".into(), vec![Modality::Pdf]);
        m.insert("claude-opus-*".into(), vec![Modality::Audio]);
        m.insert("claude-opus-5-5".into(), vec![Modality::Video]);
        assert_eq!(
            override_for(&m, "claude-opus-5-5"),
            Some(&[Modality::Video][..])
        );
        assert_eq!(
            override_for(&m, "claude-opus-4"),
            Some(&[Modality::Audio][..])
        );
        assert_eq!(
            override_for(&m, "claude-sonnet"),
            Some(&[Modality::Pdf][..])
        );
        assert_eq!(override_for(&m, "gpt"), Some(&[Modality::Text][..]));
        assert_eq!(override_for(&ModalityOverrides::new(), "gpt"), None);
    }

    #[test]
    fn verified_prefers_target_override_then_route_then_legacy() {
        let cfg = RouterConfig::parse(
            r#"
[[api_providers]]
id = "anth"
dialect = "anthropic_messages"
base_url = "http://127.0.0.1:9"
[api_providers.input_modalities]
"claude-*" = ["pdf"]

[[api_providers]]
id = "plain"
dialect = "openai_chat"
base_url = "http://127.0.0.1:9"

[subscriptions.codex.input_modalities]
"gpt-*" = ["image", "audio"]

[[models]]
model = "claude-x"
input_modalities = ["text", "pdf", "audio"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["anth", "plain"] }

[[models]]
model = "no-images"
input_modalities = ["text"]
[[models.tiers]]
target = { kind = "api_provider_pool", providers = ["plain"] }
"#,
        )
        .expect("config");
        let v = verified(&cfg, TargetRef::Api("anth"), "claude-x");
        assert_eq!(v.set.names(), vec!["text", "pdf"]);
        assert_eq!(v.source, ModalitySource::Config);
        let v = verified(&cfg, TargetRef::Api("plain"), "claude-x");
        assert_eq!(v.set.names(), vec!["text", "pdf", "audio"]);
        let v = verified(&cfg, TargetRef::Api("plain"), "no-images");
        assert_eq!(v.set.names(), vec!["text"]);
        let v = verified(&cfg, TargetRef::Api("plain"), "other");
        assert_eq!(v.set, ModalitySet::LEGACY);
        assert_eq!(v.source, ModalitySource::Static);
        let v = verified(
            &cfg,
            TargetRef::Subscription(SubscriptionProvider::Codex, SubTransport::HttpOauth),
            "gpt-6",
        );
        assert_eq!(v.set.names(), vec!["text", "image", "audio"]);
        let v = verified(
            &cfg,
            TargetRef::Subscription(SubscriptionProvider::ClaudeCode, SubTransport::HttpOauth),
            "claude-x",
        );
        assert_eq!(v.set.names(), vec!["text", "pdf", "audio"]);
    }

    #[test]
    fn acp_harnesses_are_verified_on_their_own() {
        let cfg = RouterConfig::parse(
            r#"
[subscriptions.claude_code.input_modalities]
"claude-*" = ["image", "pdf"]

[subscriptions.antigravity.acp_input_modalities]
"gemini-*" = ["image", "video"]

[[models]]
model = "claude-x"
input_modalities = ["text", "pdf", "audio"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "no-images"
input_modalities = ["text"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
"#,
        )
        .expect("config");
        let cc = SubscriptionProvider::ClaudeCode;
        let ag = SubscriptionProvider::Antigravity;
        let oauth = |p, m| verified(&cfg, TargetRef::Subscription(p, SubTransport::HttpOauth), m);
        let acp = |p, m| verified(&cfg, TargetRef::Subscription(p, SubTransport::Acp), m);
        // HTTP OAuth keeps its table; the harness falls back to it (no
        // `acp_input_modalities` entry) cut to text and images: never pdf.
        assert_eq!(
            oauth(cc, "claude-x").set.names(),
            vec!["text", "image", "pdf"]
        );
        let v = acp(cc, "claude-x");
        assert_eq!(v.set.names(), vec!["text", "image"]);
        assert_eq!(v.source, ModalitySource::Config);
        // The route's list never adds a kind to a harness but can still
        // take images away; no list at all is legacy.
        assert_eq!(acp(cc, "no-images").set.names(), vec!["text"]);
        assert_eq!(acp(cc, "other").set, ModalitySet::LEGACY);
        assert_eq!(acp(cc, "other").source, ModalitySource::Static);
        // Antigravity's Gemini models are verified for video, its Claude
        // models are not.
        assert_eq!(
            acp(ag, "gemini-4").set.names(),
            vec!["text", "image", "video"]
        );
        assert_eq!(acp(ag, "claude-y").set, ModalitySet::LEGACY);
    }

    /// With no `acp_input_modalities` entry a harness reads W1's chain
    /// (the provider table, else the route's list) cut to text and images,
    /// so an unchanged W1 config routes images to it exactly as W1 did.
    #[test]
    fn a_harness_without_its_own_entry_keeps_the_w1_chain() {
        let cfg = RouterConfig::parse(
            r#"
[subscriptions.claude_code.input_modalities]
"no-img-*" = ["text", "pdf"]
"img-*" = ["text", "image", "pdf", "audio", "video", "file"]

[subscriptions.claude_code.acp_input_modalities]
"img-acp" = ["text", "pdf"]

[[models]]
model = "img-1"
input_modalities = ["text"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }

[[models]]
model = "plain"
input_modalities = ["text", "image", "pdf"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "claude_code" }
"#,
        )
        .expect("config");
        let acp = |m| {
            verified(
                &cfg,
                TargetRef::Subscription(SubscriptionProvider::ClaudeCode, SubTransport::Acp),
                m,
            )
        };
        // Table without image: images stay away from the harness (W1).
        assert_eq!(acp("no-img-1").set.names(), vec!["text"]);
        // Table with image, route list without: the table wins (W1).
        assert_eq!(acp("img-1").set.names(), vec!["text", "image"]);
        // No table entry: the route's list, still cut to text and images.
        assert_eq!(acp("plain").set.names(), vec!["text", "image"]);
        // The harness's own entry wins outright, with no image here.
        assert_eq!(acp("img-acp").set.names(), vec!["text", "pdf"]);
        for m in ["no-img-1", "img-1", "plain"] {
            assert!(acp(m).set.is_subset_of(ModalitySet::LEGACY), "{m}");
        }
    }

    #[test]
    fn prompt_media_follows_the_acp_capabilities() {
        let none = PromptCaps::default();
        assert!(none.prompt_media().is_empty());
        let audio = PromptCaps {
            audio: true,
            ..none
        };
        assert_eq!(audio.prompt_media().names(), vec!["audio"]);
        let embedded = PromptCaps {
            embedded_context: true,
            ..none
        };
        assert_eq!(
            embedded.prompt_media().names(),
            vec!["pdf", "video", "file"]
        );
    }

    #[test]
    fn unknown_modality_names_are_rejected() {
        let err = RouterConfig::parse(
            r#"
[[models]]
model = "m"
input_modalities = ["text", "hologram"]
[[models.tiers]]
target = { kind = "subscription_pool", provider = "codex" }
"#,
        )
        .unwrap_err()
        .to_string();
        let named = "models[0].input_modalities[1]: expected one of `text`";
        assert!(err.contains(named), "{err}");
        assert!(!err.contains("hologram"), "{err}");
    }

    #[test]
    fn prompt_caps_board_and_advertised() {
        let b = PromptCapsBoard::new();
        assert_eq!(b.get("a"), None);
        let caps = PromptCaps {
            image: true,
            audio: false,
            embedded_context: true,
        };
        b.set("a", caps);
        assert_eq!(b.get("a"), Some(caps));
        assert_eq!(caps.advertised().names(), vec!["image"]);
        b.remove("a");
        assert_eq!(b.get("a"), None);
    }
}
