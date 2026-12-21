//! Family-scoped thought-signature store.
//!
//! Reasoning signatures are opaque tokens that a provider family uses to verify
//! its own earlier thinking blocks. Replaying a Claude signature to Gemini (or
//! the reverse) fails or corrupts the conversation, so every entry is keyed by
//! family and lookups are family-exact.
//!
//! Each capture may also record its [`SignatureOrigin`]: the router target
//! (account or API provider) and the upstream model that produced it. Models
//! that bind thinking to the account and model that wrote it (see the proxy's
//! replay rules) only get a block back when both match.
//!
//! Two namespaces keep private traffic apart from logged traffic:
//! - [`SignatureNamespace::Captured`]: in-memory LRU plus SQLite persistence.
//! - [`SignatureNamespace::Private`]: in-memory LRU only, never persisted, and
//!   never visible to captured lookups (and vice versa).

use lru::LruCache;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::CoreResult;
use crate::provider::ModelFamily;
use crate::storage::Database;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureNamespace {
    Private,
    Captured,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    ns: SignatureNamespace,
    family: ModelFamily,
    key: String,
}

/// Where a captured signature was produced: the router target that served it
/// (`acct:<id>` or `api:<id>`, config ids only) and the upstream model id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SignatureOrigin {
    pub target: String,
    pub model: String,
}

/// A signature and, when recorded, where it was produced.
pub type SignedOrigin = (String, Option<SignatureOrigin>);

/// A stored signature and, when known, where it was produced.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    signature: String,
    origin: Option<SignatureOrigin>,
}

impl Entry {
    fn new(signature: &str, origin: Option<&SignatureOrigin>) -> Self {
        Self {
            signature: signature.to_string(),
            origin: origin.cloned(),
        }
    }
}

/// Stable key for a thinking block: hash of its text (or a tool-call id).
pub fn signature_key(content: &str) -> String {
    hex::encode(&Sha256::digest(content.as_bytes())[..16])
}

/// Families whose signatures can be replayed, in deterministic lookup order.
const REPLAYABLE_FAMILIES: [ModelFamily; 3] = [
    ModelFamily::Claude,
    ModelFamily::Gemini,
    ModelFamily::Openai,
];

/// Content keys whose recent captured-signature misses are remembered.
const NEGATIVE_CAPACITY: usize = 4096;
/// Distinct missed signatures remembered per content key.
const NEGATIVE_PER_KEY: usize = 4;

/// Short digest of a signature (signatures can be kilobytes long).
fn sig_digest(signature: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(&Sha256::digest(signature.as_bytes())[..16]);
    out
}

pub struct ThoughtSignatureStore {
    lru: Mutex<LruCache<Key, Entry>>,
    db: Option<Database>,
    /// Captured `(content_key, signature)` pairs SQLite did not know, so a
    /// signature that is unknown (never captured, pruned) costs one query, not
    /// one per turn. A capture for a content key drops its entry.
    misses: Mutex<LruCache<String, Vec<[u8; 16]>>>,
    /// Bumped by every capture: a miss read from SQLite while a capture ran
    /// is not remembered (it may predate that capture).
    captures: AtomicU64,
}

impl ThoughtSignatureStore {
    pub fn new(capacity: usize, db: Option<Database>) -> Self {
        Self {
            lru: Mutex::new(LruCache::new(
                NonZeroUsize::new(capacity.max(1)).expect("non-zero"),
            )),
            db,
            misses: Mutex::new(LruCache::new(
                NonZeroUsize::new(NEGATIVE_CAPACITY).expect("non-zero"),
            )),
            captures: AtomicU64::new(0),
        }
    }

    /// Capture a signature emitted by `model` for `content_key`.
    /// Signatures from the `Other` family are not stored: they can never be replayed safely.
    ///
    /// `model` must be the model that *produced* the signature (the upstream
    /// model actually called), never the client's dialect or requested alias.
    pub fn capture(
        &self,
        ns: SignatureNamespace,
        model: &str,
        content_key: &str,
        signature: &str,
    ) -> CoreResult<bool> {
        self.capture_family(ns, ModelFamily::classify(model), content_key, signature)
    }

    /// Capture a signature tagged with its producing family.
    pub fn capture_family(
        &self,
        ns: SignatureNamespace,
        family: ModelFamily,
        content_key: &str,
        signature: &str,
    ) -> CoreResult<bool> {
        self.capture_from(ns, family, content_key, signature, None)
    }

    /// Capture a signature tagged with its producing family and, when known,
    /// the target and model that produced it.
    pub fn capture_from(
        &self,
        ns: SignatureNamespace,
        family: ModelFamily,
        content_key: &str,
        signature: &str,
        origin: Option<&SignatureOrigin>,
    ) -> CoreResult<bool> {
        if family == ModelFamily::Other || signature.is_empty() {
            return Ok(false);
        }
        self.captures.fetch_add(1, Ordering::SeqCst);
        self.misses.lock().pop(content_key);
        self.lru.lock().put(
            Key {
                ns,
                family,
                key: content_key.to_string(),
            },
            Entry::new(signature, origin),
        );
        if ns == SignatureNamespace::Captured
            && let Some(db) = &self.db
        {
            db.put_signature_from(
                family.as_str(),
                content_key,
                signature,
                origin.map(|o| (o.target.as_str(), o.model.as_str())),
            )?;
        }
        Ok(true)
    }

    /// Look up a signature to inject when sending to `target_model`.
    /// Returns `None` for any family mismatch, by construction.
    pub fn lookup(
        &self,
        ns: SignatureNamespace,
        target_model: &str,
        content_key: &str,
    ) -> CoreResult<Option<String>> {
        Ok(self
            .lookup_with_origin(ns, target_model, content_key)?
            .map(|(sig, _)| sig))
    }

    /// [`Self::lookup`], with where the signature was produced when known.
    pub fn lookup_with_origin(
        &self,
        ns: SignatureNamespace,
        target_model: &str,
        content_key: &str,
    ) -> CoreResult<Option<SignedOrigin>> {
        let family = ModelFamily::classify(target_model);
        if family == ModelFamily::Other {
            return Ok(None);
        }
        let k = Key {
            ns,
            family,
            key: content_key.to_string(),
        };
        if let Some(e) = self.lru.lock().get(&k).cloned() {
            return Ok(Some((e.signature, e.origin)));
        }
        if ns == SignatureNamespace::Captured
            && let Some(db) = &self.db
            && let Some(row) = db.get_signature_from(family.as_str(), content_key)?
        {
            let origin = row
                .origin_pair()
                .map(|(target, model)| SignatureOrigin { target, model });
            let sig = row.signature;
            self.lru.lock().put(k, Entry::new(&sig, origin.as_ref()));
            return Ok(Some((sig, origin)));
        }
        Ok(None)
    }

    /// Which family produced `signature` for `content_key`, if it is known.
    /// Used to strip foreign-family signatures before forwarding a request.
    ///
    /// Checks the in-memory LRU first; on a miss in the
    /// [`SignatureNamespace::Captured`] namespace it falls back to SQLite so a
    /// restart or an LRU eviction never turns a known foreign signature into an
    /// unknown one (and gets it forwarded to the wrong family). The
    /// [`SignatureNamespace::Private`] namespace never touches SQLite.
    pub fn producing_family(
        &self,
        ns: SignatureNamespace,
        content_key: &str,
        signature: &str,
    ) -> Option<ModelFamily> {
        self.provenance(ns, content_key, signature).map(|(f, _)| f)
    }

    /// Where `signature` for `content_key` was produced, when the capture
    /// recorded it (captures from older releases, or without a target, have
    /// none). Read like [`Self::producing_family`].
    pub fn origin(
        &self,
        ns: SignatureNamespace,
        content_key: &str,
        signature: &str,
    ) -> Option<SignatureOrigin> {
        self.provenance(ns, content_key, signature)
            .and_then(|(_, o)| o)
    }

    /// Producing family and origin of `signature` for `content_key`.
    fn provenance(
        &self,
        ns: SignatureNamespace,
        content_key: &str,
        signature: &str,
    ) -> Option<(ModelFamily, Option<SignatureOrigin>)> {
        if signature.is_empty() {
            return None;
        }
        {
            let g = self.lru.lock();
            for family in REPLAYABLE_FAMILIES {
                let k = Key {
                    ns,
                    family,
                    key: content_key.to_string(),
                };
                if let Some(e) = g.peek(&k).filter(|e| e.signature == signature) {
                    return Some((family, e.origin.clone()));
                }
            }
        }
        if ns != SignatureNamespace::Captured {
            return None;
        }
        let db = self.db.as_ref()?;
        let digest = sig_digest(signature);
        if self
            .misses
            .lock()
            .get(content_key)
            .is_some_and(|m| m.contains(&digest))
        {
            return None;
        }
        let epoch = self.captures.load(Ordering::SeqCst);
        let names = REPLAYABLE_FAMILIES.map(|f| f.as_str());
        let rows = match db.signatures_for_key(&names, content_key) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "thought-signature family lookup failed");
                return None;
            }
        };
        let found = REPLAYABLE_FAMILIES.into_iter().find_map(|f| {
            rows.iter()
                .find(|r| r.family == f.as_str() && r.signature == signature)
                .map(|r| {
                    let origin = r
                        .origin_pair()
                        .map(|(target, model)| SignatureOrigin { target, model });
                    (f, origin)
                })
        });
        let Some((family, origin)) = found else {
            self.remember_miss(content_key, digest, epoch);
            return None;
        };
        let k = Key {
            ns,
            family,
            key: content_key.to_string(),
        };
        let mut g = self.lru.lock();
        // A concurrent capture may have stored a newer signature for this key
        // while SQLite was read; never overwrite it with the persisted one.
        if !g.contains(&k) {
            g.put(k, Entry::new(signature, origin.as_ref()));
        }
        Some((family, origin))
    }

    /// Remember that SQLite holds no `digest` for `content_key`, unless a
    /// capture ran since `epoch` (the read may predate it).
    fn remember_miss(&self, content_key: &str, digest: [u8; 16], epoch: u64) {
        let mut g = self.misses.lock();
        if self.captures.load(Ordering::SeqCst) != epoch {
            return;
        }
        match g.get_mut(content_key) {
            Some(m) => {
                if !m.contains(&digest) {
                    if m.len() >= NEGATIVE_PER_KEY {
                        m.remove(0);
                    }
                    m.push(digest);
                }
            }
            None => {
                g.put(content_key.to_string(), vec![digest]);
            }
        }
    }

    /// Drop persisted captures older than `older_than` (bounded growth).
    pub fn prune_persisted(&self, older_than: chrono::DateTime<chrono::Utc>) -> CoreResult<usize> {
        match &self.db {
            Some(db) => db.prune_signatures(older_than),
            None => Ok(0),
        }
    }

    pub fn len(&self) -> usize {
        self.lru.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_replays_across_families() {
        let s = ThoughtSignatureStore::new(16, None);
        let k = signature_key("let me think about this");
        assert!(
            s.capture(
                SignatureNamespace::Captured,
                "claude-opus-5-5",
                &k,
                "sig-claude"
            )
            .unwrap()
        );
        assert_eq!(
            s.lookup(SignatureNamespace::Captured, "claude-sonnet-5-5", &k)
                .unwrap()
                .as_deref(),
            Some("sig-claude")
        );
        assert!(
            s.lookup(SignatureNamespace::Captured, "gemini-4-neon", &k)
                .unwrap()
                .is_none()
        );
        assert!(
            s.lookup(SignatureNamespace::Captured, "gpt-6-astra", &k)
                .unwrap()
                .is_none()
        );
        s.capture(
            SignatureNamespace::Captured,
            "gemini-4-neon",
            &k,
            "sig-gemini",
        )
        .unwrap();
        assert_eq!(
            s.lookup(SignatureNamespace::Captured, "gemini-3-flash", &k)
                .unwrap()
                .as_deref(),
            Some("sig-gemini")
        );
        assert_eq!(
            s.lookup(SignatureNamespace::Captured, "claude-opus-5-5", &k)
                .unwrap()
                .as_deref(),
            Some("sig-claude")
        );
        assert!(
            !s.capture(SignatureNamespace::Captured, "llama-4", &k, "x")
                .unwrap()
        );
    }

    #[test]
    fn private_and_captured_are_isolated_and_private_not_persisted() {
        let db = Database::open_in_memory().unwrap();
        let s = ThoughtSignatureStore::new(16, Some(db.clone()));
        let k = signature_key("secret thoughts");
        s.capture(
            SignatureNamespace::Private,
            "claude-opus-5-5",
            &k,
            "sig-private",
        )
        .unwrap();
        assert!(
            s.lookup(SignatureNamespace::Captured, "claude-opus-5-5", &k)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            s.lookup(SignatureNamespace::Private, "claude-opus-5-5", &k)
                .unwrap()
                .as_deref(),
            Some("sig-private")
        );
        assert!(db.get_signature("claude", &k).unwrap().is_none());

        s.capture(
            SignatureNamespace::Captured,
            "claude-opus-5-5",
            &k,
            "sig-logged",
        )
        .unwrap();
        assert_eq!(
            db.get_signature("claude", &k).unwrap().as_deref(),
            Some("sig-logged")
        );
        // the private entry is untouched by the captured write
        assert_eq!(
            s.lookup(SignatureNamespace::Private, "claude-opus-5-5", &k)
                .unwrap()
                .as_deref(),
            Some("sig-private")
        );
    }

    #[test]
    fn persisted_signatures_survive_restart_and_lru_evicts() {
        let db = Database::open_in_memory().unwrap();
        let k = signature_key("persist me");
        {
            let s = ThoughtSignatureStore::new(1, Some(db.clone()));
            s.capture(SignatureNamespace::Captured, "gemini-4-neon", &k, "g-sig")
                .unwrap();
            s.capture(SignatureNamespace::Captured, "gemini-4-neon", "other", "g2")
                .unwrap();
            assert_eq!(s.len(), 1);
        }
        let fresh = ThoughtSignatureStore::new(4, Some(db));
        assert_eq!(
            fresh
                .lookup(SignatureNamespace::Captured, "gemini-4-neon", &k)
                .unwrap()
                .as_deref(),
            Some("g-sig")
        );
        assert!(
            fresh
                .lookup(SignatureNamespace::Captured, "claude-opus-5-5", &k)
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn producing_family_falls_back_to_sqlite_after_restart_and_eviction() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let cases = [
            (ModelFamily::Claude, "claude thoughts", "c-sig"),
            (ModelFamily::Gemini, "gemini thoughts", "g-sig"),
            (ModelFamily::Openai, "openai thoughts", "o-sig"),
        ];
        // LRU eviction: capacity 1, every later capture evicts the earlier one.
        let s = ThoughtSignatureStore::new(1, Some(db.clone()));
        for (family, text, sig) in cases {
            s.capture_family(ns, family, &signature_key(text), sig)
                .unwrap();
        }
        s.capture_family(ns, ModelFamily::Claude, "evictor", "e-sig")
            .unwrap();
        assert_eq!(s.len(), 1);
        for (family, text, sig) in cases {
            let k = signature_key(text);
            assert_eq!(s.producing_family(ns, &k, sig), Some(family));
            // backfilled into the LRU (capacity 1 keeps the latest backfill)
            assert!(s.lru.lock().contains(&Key {
                ns,
                family,
                key: k.clone(),
            }));
        }

        // Restart: a fresh store over the same database.
        let fresh = ThoughtSignatureStore::new(8, Some(db));
        assert!(fresh.is_empty());
        for (family, text, sig) in cases {
            let k = signature_key(text);
            assert_eq!(fresh.producing_family(ns, &k, sig), Some(family));
        }
        assert_eq!(fresh.len(), 3);
    }

    #[test]
    fn producing_family_backfill_never_overwrites_a_newer_lru_entry() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("raced");
        db.put_signature("gemini", &k, "old-sig").unwrap();
        let s = ThoughtSignatureStore::new(8, Some(db));
        // A newer in-memory capture that has not reached SQLite yet.
        s.lru.lock().put(
            Key {
                ns,
                family: ModelFamily::Gemini,
                key: k.clone(),
            },
            Entry::new("new-sig", None),
        );
        assert_eq!(
            s.producing_family(ns, &k, "old-sig"),
            Some(ModelFamily::Gemini)
        );
        assert_eq!(
            s.lookup(ns, "gemini-4-neon", &k).unwrap().as_deref(),
            Some("new-sig")
        );
    }

    #[test]
    fn private_producing_family_never_reads_sqlite() {
        let db = Database::open_in_memory().unwrap();
        let k = signature_key("shared text");
        let s = ThoughtSignatureStore::new(4, Some(db.clone()));
        s.capture_family(
            SignatureNamespace::Captured,
            ModelFamily::Gemini,
            &k,
            "g-sig",
        )
        .unwrap();
        // A fresh store: the captured row exists only in SQLite.
        let fresh = ThoughtSignatureStore::new(4, Some(db.clone()));
        assert_eq!(
            fresh.producing_family(SignatureNamespace::Private, &k, "g-sig"),
            None
        );
        assert!(fresh.is_empty(), "private lookups never backfill");
        // A private capture never reaches SQLite either.
        fresh
            .capture_family(
                SignatureNamespace::Private,
                ModelFamily::Claude,
                "p",
                "p-sig",
            )
            .unwrap();
        assert!(db.get_signature("claude", "p").unwrap().is_none());
        let other = ThoughtSignatureStore::new(4, Some(db));
        assert_eq!(
            other.producing_family(SignatureNamespace::Private, "p", "p-sig"),
            None
        );
        assert_eq!(
            other.producing_family(SignatureNamespace::Captured, "p", "p-sig"),
            None
        );
    }

    #[test]
    fn producing_family_rejects_mismatched_or_empty_signatures() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("text");
        let s = ThoughtSignatureStore::new(4, Some(db.clone()));
        s.capture_family(ns, ModelFamily::Gemini, &k, "g-sig")
            .unwrap();
        assert_eq!(s.producing_family(ns, &k, "other-sig"), None);
        assert_eq!(s.producing_family(ns, &k, ""), None);
        let fresh = ThoughtSignatureStore::new(4, Some(db));
        assert_eq!(fresh.producing_family(ns, &k, "other-sig"), None);
        assert_eq!(fresh.producing_family(ns, &k, ""), None);
        assert_eq!(fresh.producing_family(ns, "unknown-key", "g-sig"), None);
        assert!(fresh.is_empty());
    }
    #[test]
    fn repeated_misses_skip_sqlite_until_a_capture_for_the_key() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("unknown text");
        let s = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(s.producing_family(ns, &k, "g-sig"), None);
        // Seeded behind the store's back: the remembered miss is not re-read.
        db.put_signature("gemini", &k, "g-sig").unwrap();
        assert_eq!(s.producing_family(ns, &k, "g-sig"), None);
        // Other signatures for the key are still looked up.
        db.put_signature("claude", &k, "c-sig").unwrap();
        assert_eq!(
            s.producing_family(ns, &k, "c-sig"),
            Some(ModelFamily::Claude)
        );
        // Any capture for the key drops its remembered misses.
        s.capture_family(ns, ModelFamily::Openai, &k, "o-sig")
            .unwrap();
        s.lru.lock().clear();
        assert_eq!(
            s.producing_family(ns, &k, "g-sig"),
            Some(ModelFamily::Gemini)
        );
        // A capture for another key leaves this key's misses alone.
        let k2 = signature_key("other unknown");
        assert_eq!(s.producing_family(ns, &k2, "x-sig"), None);
        db.put_signature("gemini", &k2, "x-sig").unwrap();
        s.capture_family(ns, ModelFamily::Claude, "unrelated", "u")
            .unwrap();
        assert_eq!(s.producing_family(ns, &k2, "x-sig"), None);
    }

    #[test]
    fn origins_are_kept_with_their_signature_and_survive_a_restart() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("bound thoughts");
        let a = SignatureOrigin {
            target: "acct:a".into(),
            model: "claude-opus-5-6".into(),
        };
        let s = ThoughtSignatureStore::new(8, Some(db.clone()));
        s.capture_from(ns, ModelFamily::Claude, &k, "sig-a", Some(&a))
            .unwrap();
        assert_eq!(s.origin(ns, &k, "sig-a"), Some(a.clone()));
        assert_eq!(s.origin(ns, &k, "other"), None);
        assert_eq!(
            s.lookup_with_origin(ns, "claude-opus-5-6", &k).unwrap(),
            Some(("sig-a".to_string(), Some(a.clone())))
        );
        // Restart: both reads come back from SQLite.
        let fresh = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(fresh.origin(ns, &k, "sig-a"), Some(a.clone()));
        let fresh = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(
            fresh
                .lookup_with_origin(ns, "claude-sonnet-5-6", &k)
                .unwrap(),
            Some(("sig-a".to_string(), Some(a.clone())))
        );
        // A later capture without an origin replaces it everywhere.
        s.capture_family(ns, ModelFamily::Claude, &k, "sig-b")
            .unwrap();
        assert_eq!(s.origin(ns, &k, "sig-b"), None);
        assert_eq!(
            s.producing_family(ns, &k, "sig-b"),
            Some(ModelFamily::Claude)
        );
        let fresh = ThoughtSignatureStore::new(8, Some(db));
        assert_eq!(fresh.origin(ns, &k, "sig-b"), None);
        assert_eq!(
            fresh.producing_family(ns, &k, "sig-b"),
            Some(ModelFamily::Claude)
        );
        // Private captures keep their origin in memory only.
        let p = SignatureNamespace::Private;
        s.capture_from(p, ModelFamily::Claude, "pk", "p-sig", Some(&a))
            .unwrap();
        assert_eq!(s.origin(p, "pk", "p-sig"), Some(a));
    }

    #[test]
    fn a_miss_read_while_a_capture_ran_is_not_remembered() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("raced miss");
        let s = ThoughtSignatureStore::new(8, Some(db.clone()));
        let epoch = s.captures.load(Ordering::SeqCst);
        s.capture_family(ns, ModelFamily::Claude, "elsewhere", "e")
            .unwrap();
        s.remember_miss(&k, sig_digest("g-sig"), epoch);
        db.put_signature("gemini", &k, "g-sig").unwrap();
        assert_eq!(
            s.producing_family(ns, &k, "g-sig"),
            Some(ModelFamily::Gemini)
        );
    }

    #[test]
    fn remembered_misses_are_bounded_per_key() {
        let db = Database::open_in_memory().unwrap();
        let ns = SignatureNamespace::Captured;
        let k = signature_key("many misses");
        let s = ThoughtSignatureStore::new(8, Some(db.clone()));
        for i in 0..=NEGATIVE_PER_KEY {
            assert_eq!(s.producing_family(ns, &k, &format!("sig-{i}")), None);
        }
        assert_eq!(
            s.misses.lock().peek(&k).map(Vec::len),
            Some(NEGATIVE_PER_KEY)
        );
        // The oldest miss was dropped: it is read from SQLite again.
        db.put_signature("claude", &k, "sig-0").unwrap();
        assert_eq!(
            s.producing_family(ns, &k, "sig-0"),
            Some(ModelFamily::Claude)
        );
    }
}
