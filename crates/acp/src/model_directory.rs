//! The models.dev directory: names and details of public models, for adding
//! one a provider's own list does not have.
//!
//! The only request is for the whole public file ([`MODELS_DEV_URL`]), made
//! when someone looks a model up and never otherwise; the lookup itself is
//! done here, so nothing typed, no provider name and no key ever leaves the
//! router. The file is read through the guarded client (public addresses
//! only, no redirect, no proxy), with a size cap and a time limit, one fetch
//! at a time, and kept in memory for [`DIRECTORY_TTL`], cut down to the
//! fields used. A failed fetch keeps the old copy and is not repeated for
//! [`DIRECTORY_RETRY`].
//!
//! The file is not trusted: every entry is read on its own with its strings,
//! lists and depth bounded, and one that makes no sense is skipped. Only what
//! the JSON parser itself refuses fails the whole file, as any failed fetch.

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use pill_router_core::catalog::{clean_display_name, discovered_model_id_ok, normalize_efforts};
use pill_router_core::config::MAX_CONTEXT_WINDOW;
use pill_router_core::netguard::{Destination, OutboundClient};
use pill_router_core::{Modality, SharedClock};
use serde::Deserialize;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

use crate::catalog_sync::looks_like_image_model;

/// The public file, the only address ever asked.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
/// How long a copy is used before the next lookup asks for a new one.
pub const DIRECTORY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long lookups leave the site alone after a failed fetch.
pub const DIRECTORY_RETRY: Duration = Duration::from_secs(60);
/// Time limit of one fetch, body included.
pub const DIRECTORY_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest file read.
pub const DIRECTORY_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Most results of one search.
pub const DIRECTORY_MAX_RESULTS: usize = 50;

/// Most models kept from one file.
const MAX_MODELS: usize = 100_000;
/// Longest string, longest list and deepest nesting read from an entry.
const MAX_STR: usize = 512;
const MAX_ITEMS: usize = 64;
const MAX_DEPTH: u8 = 5;

/// One model of the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryModel {
    /// As its section spells it, or its canonical id in [`Directory::merged`].
    pub id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u64>,
    pub input_modalities: Vec<Modality>,
    pub efforts: Vec<String>,
    pub image_generation: bool,
}

/// The models of one provider in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    id: String,
    api: Option<String>,
    models: Vec<DirectoryModel>,
}

/// One copy of the file, cut down to the fields used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directory {
    pub fetched_at: DateTime<Utc>,
    sections: Vec<Section>,
    /// Every model once, by canonical id; those without one come last.
    merged: Vec<DirectoryModel>,
}

/// What to look for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// Words that must all be in the id or the name, in any case.
    Search(&'a str),
    /// One exact id.
    Id(&'a str),
}

/// Where a provider's API lives, for comparing two: host, port and path in
/// lower case, without the scheme or a trailing slash. `None` for a template
/// (`https://${ACCOUNT}...`) or anything else that is no http(s) URL.
fn api_address(raw: &str) -> Option<String> {
    if raw.contains(['$', '{']) {
        return None;
    }
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    Some(format!("{}{port}{path}", url.host_str()?).to_ascii_lowercase())
}

/// An [`api_address`] without the `/v1` some write at its end.
fn without_v1(address: &str) -> &str {
    address.strip_suffix("/v1").unwrap_or(address)
}

/// The section of an official API whose address the file leaves out.
fn official_section(base_url: &str) -> Option<&'static str> {
    let url = Url::parse(base_url.trim()).ok()?;
    match url.host_str()? {
        "api.openai.com" => Some("openai"),
        "api.anthropic.com" => Some("anthropic"),
        "generativelanguage.googleapis.com" => Some("google"),
        _ => None,
    }
}

impl Directory {
    /// The models `lookup` finds for an API at `base_url`, at most
    /// [`DIRECTORY_MAX_RESULTS`], and whether they are that API's own ids
    /// (`true`), or canonical ids of the whole directory (`false`: how the
    /// API spells them is not known).
    pub fn find(&self, base_url: &str, lookup: Lookup<'_>) -> (bool, Vec<&DirectoryModel>) {
        let official = official_section(base_url);
        let sections = |own: &dyn Fn(&Section) -> bool| -> Vec<&Section> {
            self.sections.iter().filter(|s| own(s)).collect()
        };
        let own = match (official, api_address(base_url)) {
            (Some(id), _) => sections(&|s| s.id == id),
            (None, None) => Vec::new(),
            (None, Some(at)) => {
                let same = sections(&|s| s.api.as_ref() == Some(&at));
                if same.is_empty() {
                    let at = Some(without_v1(&at));
                    sections(&|s| s.api.as_deref().map(without_v1) == at)
                } else {
                    same
                }
            }
        };
        let exact = !own.is_empty();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut found: Vec<(u8, &DirectoryModel)> = Vec::new();
        let all = own.iter().flat_map(|s| &s.models);
        let all: Box<dyn Iterator<Item = &DirectoryModel>> = if exact {
            Box::new(all)
        } else {
            Box::new(self.merged.iter())
        };
        let words: Vec<String> = match lookup {
            Lookup::Search(q) => q.split_whitespace().map(str::to_lowercase).collect(),
            Lookup::Id(_) => Vec::new(),
        };
        for m in all {
            let rank = match lookup {
                Lookup::Id(id) if m.id == id => 0,
                Lookup::Id(_) => continue,
                Lookup::Search(_) => {
                    let id = m.id.to_lowercase();
                    let name = m.display_name.as_deref().unwrap_or("").to_lowercase();
                    if words.is_empty() || !words.iter().all(|w| id.contains(w) || name.contains(w))
                    {
                        continue;
                    }
                    // Ids that start with what was typed come first.
                    let tail = id.rsplit('/').next().unwrap_or(&id);
                    u8::from(!(id.starts_with(&words[0]) || tail.starts_with(&words[0])))
                }
            };
            if seen.insert(&m.id) {
                found.push((rank, m));
            }
        }
        // Stable: within a rank, the order they are kept in.
        found.sort_by_key(|(rank, _)| *rank);
        found.truncate(DIRECTORY_MAX_RESULTS);
        (exact, found.into_iter().map(|(_, m)| m).collect())
    }

    /// Read the file. `None` when it is no JSON object holding any model.
    fn parse(body: &[u8], fetched_at: DateTime<Utc>) -> Option<Self> {
        let raw = serde_json::from_slice::<RawFile>(body).ok()?;
        // Canonical ids first: an entry without one may still be the
        // canonical entry of its own section.
        let canonical: HashSet<&str> = raw
            .0
            .iter()
            .flat_map(|s| s.models.iter().filter_map(|(_, c)| c.as_deref()))
            .collect();
        let mut at: HashMap<String, usize> = HashMap::new();
        let mut merged: Vec<(bool, DirectoryModel)> = Vec::new();
        for s in &raw.0 {
            for (m, c) in &s.models {
                let own = format!("{}/{}", s.id, m.id);
                let id = match c {
                    Some(c) => c.clone(),
                    None if canonical.contains(own.as_str()) => own,
                    None => m.id.clone(),
                };
                // The maker's own section describes a model best.
                let maker = id.split_once('/').is_some_and(|(p, _)| p == s.id);
                let entry = DirectoryModel {
                    id: id.clone(),
                    image_generation: looks_like_image_model(&id),
                    ..m.clone()
                };
                match at.get(&id) {
                    Some(&i) if maker && !merged[i].0 => merged[i] = (true, entry),
                    Some(_) => {}
                    None => {
                        at.insert(id, merged.len());
                        merged.push((maker, entry));
                    }
                }
            }
        }
        merged.sort_by(|(_, a), (_, b)| {
            let known = |m: &DirectoryModel| canonical.contains(m.id.as_str());
            known(b).cmp(&known(a)).then_with(|| a.id.cmp(&b.id))
        });
        let sections: Vec<Section> = raw
            .0
            .into_iter()
            .map(|s| {
                let mut models: Vec<_> = s.models.into_iter().map(|(m, _)| m).collect();
                models.sort_by(|a, b| a.id.cmp(&b.id));
                Section {
                    id: s.id,
                    api: s.api,
                    models,
                }
            })
            .collect();
        (!merged.is_empty()).then(|| Self {
            fetched_at,
            sections,
            merged: merged.into_iter().map(|(_, m)| m).collect(),
        })
    }
}

/// A model and its canonical id.
type RawModel = (DirectoryModel, Option<String>);

struct RawSection {
    id: String,
    api: Option<String>,
    models: Vec<RawModel>,
}

/// The sections of the file, read entry by entry.
struct RawFile(Vec<RawSection>);

impl<'de> Deserialize<'de> for RawFile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct File;
        impl<'de> Visitor<'de> for File {
            type Value = RawFile;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of providers")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawFile, A::Error> {
                let mut out = Vec::new();
                let mut left = MAX_MODELS;
                while let Some(id) = map.next_key::<String>()? {
                    let (api, models) = map.next_value_seed(ProviderSeed { left: &mut left })?;
                    if !models.is_empty() && id.len() <= MAX_STR {
                        out.push(RawSection { id, api, models });
                    }
                }
                Ok(RawFile(out))
            }
        }
        d.deserialize_map(File)
    }
}

/// Visitor methods that accept every scalar as `$none`, and read a list to
/// its end for the same, so a value of the wrong type never stops the file.
/// A value the parser itself refuses does, wherever it is read: a number out
/// of range (`1e999`), or a string with half a surrogate pair (`"\ud800"`).
/// The fetch then failed, and the old copy stays.
macro_rules! anything_else {
    ($none:expr) => {
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok($none)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok($none)
        }
    };
}

/// One provider: its `api` address and `models`.
struct ProviderSeed<'a> {
    left: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for ProviderSeed<'_> {
    type Value = (Option<String>, Vec<RawModel>);
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ProviderSeed<'_> {
    type Value = (Option<String>, Vec<RawModel>);
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a provider")
    }
    anything_else!((None, Vec::new()));
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut api = None;
        let mut models = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "api" => {
                    let v = map.next_value_seed(Bounded(0))?;
                    api = v.as_str().and_then(api_address);
                }
                "models" => {
                    let left = &mut *self.left;
                    models = map.next_value_seed(ModelsSeed { left })?;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok((api, models))
    }
}

/// A provider's `models`: id to model.
struct ModelsSeed<'a> {
    left: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for ModelsSeed<'_> {
    type Value = Vec<RawModel>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ModelsSeed<'_> {
    type Value = Vec<RawModel>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("models by id")
    }
    anything_else!(Vec::new());
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(id) = map.next_key::<String>()? {
            if *self.left == 0 {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let v = map.next_value_seed(Bounded(MAX_DEPTH))?;
            if let Some(m) = read_model(id, &v) {
                *self.left -= 1;
                out.push(m);
            }
        }
        Ok(out)
    }
}

/// Any JSON value, cut down to what an entry may need: nothing nested more
/// than this many levels, [`MAX_ITEMS`] members at each, and no string over
/// [`MAX_STR`] bytes (`null` in place of what is left out).
#[derive(Clone, Copy)]
struct Bounded(u8);

impl<'de> DeserializeSeed<'de> for Bounded {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Bounded {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(if v.len() <= MAX_STR {
            Value::from(v)
        } else {
            Value::Null
        })
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while self.0 > 0 && out.len() < MAX_ITEMS {
            match seq.next_element_seed(Bounded(self.0 - 1))? {
                Some(v) => out.push(v),
                None => return Ok(Value::Array(out)),
            }
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if self.0 == 0 || out.len() >= MAX_ITEMS || key.len() > MAX_STR {
                map.next_value::<IgnoredAny>()?;
            } else {
                let v = map.next_value_seed(Bounded(self.0 - 1))?;
                out.insert(key, v);
            }
        }
        Ok(Value::Object(out))
    }
}

/// One entry under `id`; `None` when it is not a model that can be added.
fn read_model(id: String, v: &Value) -> Option<RawModel> {
    if !v.is_object() || !discovered_model_id_ok(&id) {
        return None;
    }
    let list = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let context_window = v
        .get("limit")
        .and_then(|l| l.get("context"))
        .and_then(Value::as_u64)
        .filter(|n| (1..=MAX_CONTEXT_WINDOW).contains(n));
    let mut input_modalities: Vec<Modality> = Vec::new();
    for name in list(v.get("modalities").and_then(|m| m.get("input"))) {
        if let Some(m) = Modality::ALL.into_iter().find(|m| m.as_str() == name)
            && !input_modalities.contains(&m)
        {
            input_modalities.push(m);
        }
    }
    let efforts = normalize_efforts(
        v.get("reasoning_options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|o| o.get("type").and_then(Value::as_str) == Some("effort"))
            .flat_map(|o| list(o.get("values"))),
    );
    let canonical = v
        .get("canonical_model_id")
        .and_then(Value::as_str)
        .filter(|c| discovered_model_id_ok(c))
        .map(str::to_string);
    let model = DirectoryModel {
        display_name: clean_display_name(v.get("name").and_then(Value::as_str).map(str::to_string)),
        context_window,
        input_modalities,
        efforts,
        image_generation: looks_like_image_model(&id),
        id,
    };
    Some((model, canonical))
}

#[derive(Default)]
struct Held {
    copy: Option<Arc<Directory>>,
    /// When the last fetch failed, if none has worked since.
    failed_at: Option<DateTime<Utc>>,
}

/// The directory and its one fetcher (see the module docs).
pub struct ModelDirectory {
    http: OutboundClient,
    clock: SharedClock,
    source: Mutex<(String, Destination)>,
    held: Arc<Mutex<Held>>,
    /// Held for the length of a fetch.
    fetching: Arc<tokio::sync::Mutex<()>>,
}

/// Whether `at` is less than `span` before `now`.
fn within(at: DateTime<Utc>, now: DateTime<Utc>, span: Duration) -> bool {
    (now - at).to_std().is_ok_and(|age| age < span)
}

impl ModelDirectory {
    pub fn new(http: OutboundClient, clock: SharedClock) -> Self {
        Self {
            http,
            clock,
            source: Mutex::new((MODELS_DEV_URL.to_string(), Destination::PublicOnly)),
            held: Arc::default(),
            fetching: Arc::default(),
        }
    }

    /// Read the file from `url` instead (tests, which never ask the real one).
    pub fn set_source(&self, url: &str, to: Destination) {
        *self.source.lock() = (url.to_string(), to);
    }

    /// What can be used without asking the site, if that settles it: a fresh
    /// copy, or, soon after a failure, the old one or none.
    fn settled(&self) -> Option<Option<Arc<Directory>>> {
        let now = self.clock.now();
        let held = self.held.lock();
        let fresh = held
            .copy
            .as_ref()
            .is_some_and(|d| within(d.fetched_at, now, DIRECTORY_TTL));
        let resting = held
            .failed_at
            .is_some_and(|at| within(at, now, DIRECTORY_RETRY));
        (fresh || resting).then(|| held.copy.clone())
    }

    /// The directory, fetched now when there is no fresh copy. `None`: the
    /// site cannot be reached and no older copy is held.
    pub async fn get(&self) -> Option<Arc<Directory>> {
        if let Some(d) = self.settled() {
            return d;
        }
        let turn = self.fetching.clone().lock_owned().await;
        // Someone else may have fetched it while this one waited.
        if let Some(d) = self.settled() {
            return d;
        }
        let (url, to) = self.source.lock().clone();
        let (http, clock, held) = (self.http.clone(), self.clock.clone(), self.held.clone());
        // On a task of its own: a lookup given up (the next letter typed)
        // must not throw the download away.
        let fetch = tokio::spawn(async move {
            let _turn = turn;
            let now = clock.now();
            let got = tokio::time::timeout(DIRECTORY_TIMEOUT, fetch(&http, &url, to, now)).await;
            match got.unwrap_or_else(|_| Err("timed out".to_string())) {
                Ok(d) => {
                    *held.lock() = Held {
                        copy: Some(Arc::new(d)),
                        failed_at: None,
                    };
                }
                Err(why) => {
                    held.lock().failed_at = Some(clock.now());
                    tracing::warn!(error = %why, "could not read the models.dev directory");
                }
            }
        });
        // Its outcome is in `held`.
        let _ = fetch.await;
        self.held.lock().copy.clone()
    }
}

/// Ask for the file and read it. Errors are plain words.
async fn fetch(
    http: &OutboundClient,
    url: &str,
    to: Destination,
    now: DateTime<Utc>,
) -> Result<Directory, String> {
    let text = pill_router_core::netguard::error_text;
    let mut resp = http
        .get(to, url)
        .map_err(|why| why.to_string())?
        .header("accept", "application/json")
        .send()
        .await
        .map_err(text)?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(text)? {
        if body.len() + chunk.len() > DIRECTORY_MAX_BYTES {
            return Err("the file is too large".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    // Megabytes of JSON: not on a request thread.
    tokio::task::spawn_blocking(move || Directory::parse(&body, now))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| "the file is not a model directory".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use pill_router_core::{Clock, ManualClock};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn file() -> Value {
        json!({
            "openrouter": {
                "id": "openrouter", "api": "https://OpenRouter.ai/api/v1/", "name": "OpenRouter",
                "models": {
                    "acme/big-1": {
                        "id": "acme/big-1", "name": "Acme Big 1",
                        "canonical_model_id": "acme/big-1",
                        "limit": {"context": 1000}, "modalities": {"input": ["text"]}
                    },
                    "acme/small-1:free": {
                        "id": "acme/small-1:free", "name": "Acme Small 1 (free)",
                        "canonical_model_id": "acme/small-1"
                    }
                }
            },
            "acme": {
                "id": "acme", "api": "https://api.acme.example/v1",
                "models": {
                    "big-1": {
                        "id": "big-1", "name": "Big\u{202E} One",
                        "limit": {"context": 200000, "output": 5},
                        "modalities": {"input": ["text", "image", "smell", "pdf", "text"]},
                        "reasoning_options": [
                            {"type": "toggle"},
                            {"type": "effort", "values": ["high", "low", "NOT OK!", 7]},
                            {"type": "budget_tokens", "min": 1}
                        ]
                    },
                    "paint-image": {"id": "paint-image", "name": "Paint"}
                }
            },
            "openai": {"id": "openai", "models": {"gpt-9": {"id": "gpt-9", "name": "GPT-9"}}},
            "templated": {
                "api": "https://${ACCOUNT}.example/v1",
                "models": {"t-1": {"name": "T"}}
            }
        })
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-31T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn directory(v: &Value) -> Directory {
        Directory::parse(v.to_string().as_bytes(), now()).unwrap()
    }

    fn ids(found: &(bool, Vec<&DirectoryModel>)) -> Vec<String> {
        found.1.iter().map(|m| m.id.clone()).collect()
    }

    #[test]
    fn a_known_api_is_searched_in_its_own_section() {
        let d = directory(&file());
        for base in [
            "https://openrouter.ai/api/v1",
            "http://OPENROUTER.ai/API/v1/",
        ] {
            let found = d.find(base, Lookup::Search("acme"));
            assert!(found.0, "{base}");
            assert_eq!(ids(&found), ["acme/big-1", "acme/small-1:free"], "{base}");
        }
        // A `/v1` at the end counts only between two that differ in it.
        let mut v = file();
        v["bare"] = json!({"api": "https://bare.example", "models": {"b-1": {}}});
        v["both"] = json!({"api": "https://both.example/v1", "models": {"with": {}}});
        v["both-bare"] = json!({"api": "https://both.example", "models": {"without": {}}});
        let twin = directory(&v);
        for (base, want) in [
            ("https://bare.example/v1", Some("b-1")),
            ("https://bare.example/v1/", Some("b-1")),
            ("https://bare.example", Some("b-1")),
            ("https://api.acme.example", Some("big-1")),
            ("https://both.example/v1", Some("with")),
            ("https://both.example/", Some("without")),
            ("https://bare.example/v2", None),
            ("https://bare.example/v1/v1", None),
            ("https://bare.example/api/v1", None),
        ] {
            let (exact, found) = twin.find(base, Lookup::Search(want.unwrap_or("b-1")));
            assert_eq!(exact, want.is_some(), "{base}");
            if let Some(id) = want {
                assert_eq!(found.len(), 1, "{base}");
                assert_eq!(found[0].id, id, "{base}");
            }
        }
        // The file has no address for these.
        let found = d.find("https://api.openai.com/v1", Lookup::Search("gpt"));
        assert_eq!((found.0, ids(&found)), (true, vec!["gpt-9".to_string()]));
        // Known, and simply without it.
        let found = d.find("https://api.openai.com/v1", Lookup::Search("acme"));
        assert_eq!((found.0, ids(&found)), (true, vec![]));

        let (exact, one) = d.find("https://api.acme.example/v1", Lookup::Id("big-1"));
        assert!(exact);
        assert_eq!(
            one,
            [&DirectoryModel {
                id: "big-1".into(),
                display_name: Some("Big One".into()),
                context_window: Some(200_000),
                input_modalities: vec![Modality::Text, Modality::Image, Modality::Pdf],
                efforts: vec!["low".into(), "high".into()],
                image_generation: false,
            }]
        );
        let (_, one) = d.find("https://api.acme.example/v1", Lookup::Id("paint-image"));
        assert!(one[0].image_generation);
        assert!(
            d.find("https://api.acme.example/v1", Lookup::Id("BIG-1"))
                .1
                .is_empty()
        );
    }

    #[test]
    fn an_unknown_api_gets_each_model_once_by_its_canonical_id() {
        let d = directory(&file());
        for base in [
            "https://elsewhere.example/v1",
            "https://${ACCOUNT}.example/v1",
        ] {
            let found = d.find(base, Lookup::Search("big"));
            assert!(!found.0);
            assert_eq!(ids(&found), ["acme/big-1"]);
            // The maker's own entry describes it.
            assert_eq!(found.1[0].context_window, Some(200_000));
        }
        let found = d.find("https://elsewhere.example/v1", Lookup::Search("SMALL free"));
        assert_eq!(ids(&found), ["acme/small-1"]);
        // One reseller's own variant comes after the models that have makers.
        let mut v = file();
        v["resale"] = json!({"models": {"aaa/big-1-remix": {}, "big-1-turbo": {}}});
        let d = directory(&v);
        let found = d.find("https://elsewhere.example/v1", Lookup::Search("big"));
        assert_eq!(
            ids(&found),
            ["acme/big-1", "aaa/big-1-remix", "big-1-turbo"]
        );
        let found = d.find("https://elsewhere.example/v1", Lookup::Id("gpt-9"));
        assert_eq!(ids(&found), ["gpt-9"]);
    }

    #[test]
    fn results_are_capped_with_ids_that_start_with_the_text_first() {
        let mut models = serde_json::Map::new();
        for i in 0..80 {
            models.insert(format!("a-{i:02}-zed"), json!({}));
        }
        models.insert("zed-1".into(), json!({}));
        let d = directory(&json!({"p": {"api": "https://p.example", "models": models}}));
        let found = d.find("https://p.example/", Lookup::Search("zed"));
        assert_eq!(found.1.len(), DIRECTORY_MAX_RESULTS);
        assert_eq!(ids(&found)[..2], ["zed-1", "a-00-zed"]);
    }

    #[test]
    fn bad_entries_are_skipped_and_never_the_file() {
        let long = "x".repeat(MAX_STR + 1);
        let mut deep = json!(1);
        for _ in 0..60 {
            deep = json!([deep]);
        }
        let v = json!({
            "a": 1, "b": null, "c": [1, {"x": [2]}], "d": "s", "e": {"models": [1]},
            "f": {"models": {"has space": {}, "no-object": 3, "listed": [], "../up": {}, "": {}}},
            "g": {"api": 5, "models": {
                "ok": {"name": 4, "limit": {"context": -1}, "modalities": {"input": "text"},
                       "reasoning_options": {"type": "effort"}, "canonical_model_id": 9, "deep": deep},
                "named": {"name": long, "limit": {"context": 999_999_999_999_u64}, "modalities": [],
                          "reasoning_options": [{"type": "effort", "values": "high"}, 3],
                          "canonical_model_id": "not an id"},
                "wide": {"reasoning_options": [{"type": "effort", "values":
                          (0..500).map(|i| format!("e{i:03}")).collect::<Vec<_>>()}]}
            }}
        });
        let d = directory(&v);
        assert_eq!(d.sections.len(), 1);
        let found = d.find("https://x.example", Lookup::Search("o"));
        assert_eq!(ids(&found), ["ok"]);
        assert_eq!(
            found.1[0],
            &DirectoryModel {
                id: "ok".into(),
                display_name: None,
                context_window: None,
                input_modalities: vec![],
                efforts: vec![],
                image_generation: false,
            }
        );
        let named = d.find("https://x.example", Lookup::Id("named")).1[0];
        assert_eq!((&named.display_name, named.context_window), (&None, None));
        let wide = d.find("https://x.example", Lookup::Id("wide")).1[0];
        assert_eq!(wide.efforts.len(), MAX_ITEMS);
        // The same key twice: the last one counts, the file still reads.
        let twice = br#"{"p":{"models":{"m":{"name":"A","name":"B"}}}}"#;
        let d = Directory::parse(twice, now()).unwrap();
        let m = d.find("", Lookup::Id("m")).1[0];
        assert_eq!(m.display_name.as_deref(), Some("B"));

        for bad in [
            "",
            "[]",
            "{}",
            "null",
            "{\"p\":",
            "<html>",
            // Refused by the parser itself, not read as a bad entry.
            r#"{"p":{"models":{"ok":{},"m":{"x":1e999}}}}"#,
            r#"{"p":{"models":{"ok":{},"m":{"x":"\ud800"}}}}"#,
        ] {
            assert_eq!(Directory::parse(bad.as_bytes(), now()), None, "{bad}");
        }
    }

    /// What the mock site answers next, and how often it was asked.
    #[derive(Clone)]
    struct Site {
        hits: Arc<AtomicUsize>,
        /// How often the address every answer's `Location` names was asked.
        moved: Arc<AtomicUsize>,
        answer: Arc<Mutex<(StatusCode, Vec<u8>)>>,
    }

    async fn site() -> (Site, ModelDirectory, ManualClock) {
        let site = Site {
            hits: Arc::default(),
            moved: Arc::default(),
            answer: Arc::new(Mutex::new((
                StatusCode::OK,
                file().to_string().into_bytes(),
            ))),
        };
        let s = site.clone();
        let moved = site.moved.clone();
        let app = axum::Router::new()
            .route(
                "/api.json",
                axum::routing::get(move || {
                    let s = s.clone();
                    async move {
                        s.hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let (status, body) = s.answer.lock().clone();
                        (status, [("location", "/moved.json")], body)
                    }
                }),
            )
            .route(
                "/moved.json",
                axum::routing::get(move || {
                    moved.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(file().to_string())
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let clock = ManualClock::new(now());
        let http = OutboundClient::new(Duration::from_secs(5));
        let d = ModelDirectory::new(http, Arc::new(clock.clone()));
        d.set_source(&format!("http://{addr}/api.json"), Destination::Any);
        (site, d, clock)
    }

    #[tokio::test]
    async fn one_fetch_serves_lookups_at_once_and_for_a_day() {
        let (site, d, clock) = site().await;
        assert_eq!(
            site.hits.load(Ordering::SeqCst),
            0,
            "nothing before a lookup"
        );
        let (a, b, c) = tokio::join!(d.get(), d.get(), d.get());
        assert!(a.is_some() && a == b && b == c);
        assert_eq!(site.hits.load(Ordering::SeqCst), 1);
        clock.advance(chrono::Duration::hours(23));
        d.get().await.unwrap();
        assert_eq!(site.hits.load(Ordering::SeqCst), 1);
        clock.advance(chrono::Duration::hours(1));
        assert_eq!(d.get().await.unwrap().fetched_at, clock.now());
        assert_eq!(site.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_lookup_given_up_does_not_stop_the_fetch() {
        let (site, d, _) = site().await;
        let gave_up = tokio::time::timeout(Duration::from_millis(10), d.get()).await;
        assert!(gave_up.is_err());
        assert!(d.get().await.is_some());
        assert_eq!(site.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_fetch_keeps_the_old_copy_and_rests() {
        let (site, d, clock) = site().await;
        let first = d.get().await.unwrap();
        clock.advance(chrono::Duration::hours(25));
        // A good file but for its length, padded to `len` bytes.
        let padded = |len: usize| {
            let mut body = file().to_string().into_bytes();
            body.resize(len, b' ');
            body
        };
        for (status, body) in [
            (StatusCode::INTERNAL_SERVER_ERROR, b"{}".to_vec()),
            (StatusCode::FOUND, b"{}".to_vec()),
            (StatusCode::OK, b"<html>".to_vec()),
            (StatusCode::OK, padded(DIRECTORY_MAX_BYTES + 1)),
        ] {
            *site.answer.lock() = (status, body);
            let before = site.hits.load(Ordering::SeqCst);
            assert_eq!(d.get().await.as_ref(), Some(&first), "{status}");
            d.get().await.unwrap();
            assert_eq!(site.hits.load(Ordering::SeqCst), before + 1, "{status}");
            clock.advance(chrono::Duration::seconds(61));
        }
        assert_eq!(site.moved.load(Ordering::SeqCst), 0, "a redirect followed");
        // One byte less is read.
        *site.answer.lock() = (StatusCode::OK, padded(DIRECTORY_MAX_BYTES));
        assert_eq!(d.get().await.unwrap().fetched_at, clock.now());
    }

    #[tokio::test]
    async fn a_site_never_reached_gives_none_and_a_local_address_is_refused() {
        let (site, d, _) = site().await;
        let url = d.source.lock().0.clone();
        d.set_source(&url, Destination::PublicOnly);
        assert!(d.get().await.is_none());
        assert_eq!(site.hits.load(Ordering::SeqCst), 0);
        let real = ModelDirectory::new(
            OutboundClient::new(Duration::from_secs(1)),
            pill_router_core::system_clock(),
        );
        assert_eq!(
            *real.source.lock(),
            (MODELS_DEV_URL.to_string(), Destination::PublicOnly)
        );
    }
}
