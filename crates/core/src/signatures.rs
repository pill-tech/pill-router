//! Family-scoped thought-signature store.
//!
//! Reasoning signatures are opaque tokens that a provider family uses to verify
//! its own earlier thinking blocks. Replaying a Claude signature to Gemini (or
//! the reverse) fails or corrupts the conversation, so every entry is keyed by
//! family and lookups are family-exact.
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
use std::time::{Duration, Instant};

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

/// Stable key for a thinking block: hash of its text (or a tool-call id).
pub fn signature_key(content: &str) -> String {
    hex::encode(&Sha256::digest(content.as_bytes())[..16])
}

/// Families whose signatures can be replayed, in deterministic lookup order.
const REPLAYABLE_FAMILIES: [ModelFamily; 4] = [
    ModelFamily::Claude,
    ModelFamily::Gemini,
    ModelFamily::Openai,
    ModelFamily::Grok,
];

/// Content keys whose recent captured-signature misses are remembered.
const NEGATIVE_CAPACITY: usize = 4096;
/// Distinct missed signatures remembered per content key.
const NEGATIVE_PER_KEY: usize = 4;

/// `family` column of the rows that hold a target's reported family (see
/// [`ThoughtSignatureStore::note_target`]). No [`ModelFamily`] has this name,
/// so such a row is never read as a signature.
const TARGET_ROWS: &str = "target";
/// Targets whose reported family is remembered in memory.
const TARGET_CAPACITY: usize = 1024;
/// A target's row is written again once it is this old, so that one still in
/// use is never pruned.
const TARGET_REWRITE: Duration = Duration::from_secs(24 * 60 * 60);

/// What is remembered of a target.
#[derive(Clone, Copy)]
struct TargetReport {
    /// `None`: its replies name no known family, or none came yet.
    family: Option<ModelFamily>,
    /// SQLite may hold a row for it.
    row: bool,
    /// When this process last wrote that row.
    saved: Option<Instant>,
}

/// Which family produced each recorded blob, by the blob's hash.
type BlobCache = Mutex<LruCache<String, ModelFamily>>;

/// Short digest of a signature (signatures can be kilobytes long).
fn sig_digest(signature: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(&Sha256::digest(signature.as_bytes())[..16]);
    out
}

pub struct ThoughtSignatureStore {
    lru: Mutex<LruCache<Key, String>>,
    db: Option<Database>,
    /// Captured `(content_key, signature)` pairs SQLite did not know, so a
    /// signature that is unknown (never captured, pruned) costs one query, not
    /// one per turn. A capture for a content key drops its entry.
    misses: Mutex<LruCache<String, Vec<[u8; 16]>>>,
    /// Bumped by every capture: a miss read from SQLite while a capture ran
    /// is not remembered (it may predate that capture).
    captures: AtomicU64,
    /// The family each target's replies last reported, by target key, kept
    /// apart for private and logged requests.
    targets: Mutex<LruCache<(SignatureNamespace, String), TargetReport>>,
    /// Records of logged requests' blobs ([`Self::record_blob`]), all of them
    /// in SQLite too. Not in `lru`: a long conversation replays thousands.
    captured_blobs: BlobCache,
    /// Those of private requests, which exist nowhere else: no logged request
    /// pushes one out.
    private_blobs: BlobCache,
}

impl ThoughtSignatureStore {
    /// `capacity`: how many signatures are kept in memory, and how many blob
    /// records of private and of logged requests each.
    pub fn new(capacity: usize, db: Option<Database>) -> Self {
        let capacity = NonZeroUsize::new(capacity.max(1)).expect("non-zero");
        Self {
            lru: Mutex::new(LruCache::new(capacity)),
            db,
            misses: Mutex::new(LruCache::new(
                NonZeroUsize::new(NEGATIVE_CAPACITY).expect("non-zero"),
            )),
            captures: AtomicU64::new(0),
            targets: Mutex::new(LruCache::new(
                NonZeroUsize::new(TARGET_CAPACITY).expect("non-zero"),
            )),
            captured_blobs: Mutex::new(LruCache::new(capacity)),
            private_blobs: Mutex::new(LruCache::new(capacity)),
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
            signature.to_string(),
        );
        if ns == SignatureNamespace::Captured
            && let Some(db) = &self.db
        {
            db.put_signature(family.as_str(), content_key, signature)?;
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
        let family = ModelFamily::classify(target_model);
        if family == ModelFamily::Other {
            return Ok(None);
        }
        let k = Key {
            ns,
            family,
            key: content_key.to_string(),
        };
        if let Some(sig) = self.lru.lock().get(&k).cloned() {
            return Ok(Some(sig));
        }
        if ns == SignatureNamespace::Captured
            && let Some(db) = &self.db
            && let Some(sig) = db.get_signature(family.as_str(), content_key)?
        {
            self.lru.lock().put(k, sig.clone());
            return Ok(Some(sig));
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
                if g.peek(&k).is_some_and(|s| s == signature) {
                    return Some(family);
                }
            }
        }
        if ns != SignatureNamespace::Captured {
            return None;
        }
        let family = self.persisted_family(content_key, signature)?;
        let k = Key {
            ns,
            family,
            key: content_key.to_string(),
        };
        let mut g = self.lru.lock();
        // A concurrent capture may have stored a newer signature for this key
        // while SQLite was read; never overwrite it with the persisted one.
        if !g.contains(&k) {
            g.put(k, signature.to_string());
        }
        Some(family)
    }

    /// The family SQLite holds `signature` under for `content_key`. A miss is
    /// remembered, so that it is read once.
    fn persisted_family(&self, content_key: &str, signature: &str) -> Option<ModelFamily> {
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
        let found = REPLAYABLE_FAMILIES.into_iter().find(|f| {
            rows.iter()
                .any(|(name, sig)| name == f.as_str() && sig == signature)
        });
        if found.is_none() {
            self.remember_miss(content_key, digest, epoch);
        }
        found
    }

    fn blobs(&self, ns: SignatureNamespace) -> &BlobCache {
        match ns {
            SignatureNamespace::Private => &self.private_blobs,
            SignatureNamespace::Captured => &self.captured_blobs,
        }
    }

    /// Record that `family` produced the opaque reasoning value whose hash is
    /// `blob`. As with [`Self::capture_family`], nothing is kept for `Other`
    /// and a private record is never persisted.
    pub fn record_blob(
        &self,
        ns: SignatureNamespace,
        family: ModelFamily,
        blob: &str,
    ) -> CoreResult<()> {
        if family == ModelFamily::Other || blob.is_empty() {
            return Ok(());
        }
        self.captures.fetch_add(1, Ordering::SeqCst);
        self.misses.lock().pop(blob);
        self.blobs(ns).lock().put(blob.to_string(), family);
        if ns == SignatureNamespace::Captured
            && let Some(db) = &self.db
        {
            db.put_signature(family.as_str(), blob, blob)?;
        }
        Ok(())
    }

    /// The family [`Self::record_blob`] recorded for the hash `blob`. Like
    /// [`Self::producing_family`], it outlives a restart or an eviction for
    /// logged requests and never reads SQLite for private ones.
    pub fn blob_family(&self, ns: SignatureNamespace, blob: &str) -> Option<ModelFamily> {
        if let Some(f) = self.blobs(ns).lock().get(blob) {
            return Some(*f);
        }
        if ns != SignatureNamespace::Captured {
            return None;
        }
        let family = self.persisted_family(blob, blob)?;
        // A record made while SQLite was read is newer.
        Some(
            *self
                .blobs(ns)
                .lock()
                .get_or_insert(blob.to_string(), || family),
        )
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

    /// Remember that the latest reply of `target` (a hashed key) names a model
    /// of `family`. `Other` forgets what was learned: a host that served one
    /// reply from another model is known by its wire again at the next.
    ///
    /// What logged requests learn outlives a restart, for as long as captured
    /// signatures do. What private ones learn stays in memory and is used by
    /// private ones alone.
    pub fn note_target(&self, ns: SignatureNamespace, target: &str, family: ModelFamily) {
        let family = Some(family).filter(|f| *f != ModelFamily::Other);
        // Nearly every reply names a model of no known family or the one
        // known already. This reads SQLite at most once per target.
        let known = self.target_family(ns, target);
        let db = match &self.db {
            Some(db) if ns == SignatureNamespace::Captured => Some(db),
            _ => None,
        };
        // Held while SQLite is written, which is rare, so that two replies
        // leave the same family in both.
        let mut g = self.targets.lock();
        let key = (ns, target.to_string());
        let old = g.get(&key).copied();
        let mut new = TargetReport {
            family,
            row: old.is_some_and(|t| t.row),
            saved: old.filter(|t| t.family == family).and_then(|t| t.saved),
        };
        if family.is_none() && known.is_none() && old.is_none_or(|t| t.family.is_none()) && !new.row
        {
            return;
        }
        let written = match (db, family) {
            (Some(db), Some(f)) if new.saved.is_none_or(|at| at.elapsed() >= TARGET_REWRITE) => {
                // Even a failed write may have left one.
                new.row = true;
                new.saved = Some(Instant::now());
                db.put_signature(TARGET_ROWS, target, f.as_str())
            }
            (Some(db), None) if new.row => db
                .delete_signature(TARGET_ROWS, target)
                .map(|()| new.row = false),
            _ => Ok(()),
        };
        g.put(key, new);
        drop(g);
        if let Err(e) = written {
            tracing::warn!(error = %e, "recording a target's model family failed");
        }
    }

    /// The family [`Self::note_target`] last recorded for `target`. Private
    /// requests go by what logged ones learned until they learn their own.
    pub fn target_family(&self, ns: SignatureNamespace, target: &str) -> Option<ModelFamily> {
        {
            let mut g = self.targets.lock();
            for ns in [ns, SignatureNamespace::Captured] {
                if let Some(t) = g.get(&(ns, target.to_string())) {
                    return t.family;
                }
            }
        }
        let row = match self.db.as_ref()?.get_signature(TARGET_ROWS, target) {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!(error = %e, "reading a target's model family failed");
                return None;
            }
        };
        let read = TargetReport {
            family: row
                .as_ref()
                .and_then(|name| REPLAYABLE_FAMILIES.into_iter().find(|f| f.as_str() == name)),
            row: row.is_some(),
            saved: None,
        };
        // A report that came while SQLite was read is newer.
        self.targets
            .lock()
            .get_or_insert((SignatureNamespace::Captured, target.to_string()), || read)
            .family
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
            "new-sig".into(),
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
    fn a_targets_reported_family_outlives_a_restart_unless_private() {
        let db = Database::open_in_memory().unwrap();
        let (captured, private) = (SignatureNamespace::Captured, SignatureNamespace::Private);
        let s = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(s.target_family(captured, "t"), None);
        s.note_target(captured, "t", ModelFamily::Openai);
        s.note_target(captured, "t", ModelFamily::Grok);
        s.note_target(private, "p", ModelFamily::Grok);
        // Private requests go by what logged ones learned, not the reverse.
        for (ns, t, want) in [
            (captured, "t", Some(ModelFamily::Grok)),
            (private, "t", Some(ModelFamily::Grok)),
            (private, "p", Some(ModelFamily::Grok)),
            (captured, "p", None),
        ] {
            assert_eq!(s.target_family(ns, t), want, "{ns:?} {t}");
        }
        // The latest report is the one kept, and it is no signature.
        let fresh = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(fresh.target_family(captured, "t"), Some(ModelFamily::Grok));
        assert_eq!(fresh.target_family(private, "p"), None);
        assert_eq!(fresh.producing_family(captured, "t", "grok"), None);
        // A logged request after a private one still writes it down.
        s.note_target(captured, "p", ModelFamily::Grok);
        let fresh = ThoughtSignatureStore::new(8, Some(db.clone()));
        assert_eq!(fresh.target_family(captured, "p"), Some(ModelFamily::Grok));
        // It is pruned with the signatures.
        s.prune_persisted(chrono::Utc::now() + chrono::Duration::days(1))
            .unwrap();
        let fresh = ThoughtSignatureStore::new(8, Some(db));
        assert_eq!(fresh.target_family(captured, "t"), None);
    }

    #[test]
    fn a_report_of_no_known_family_forgets_what_was_learned() {
        let (captured, private) = (SignatureNamespace::Captured, SignatureNamespace::Private);
        for restart in [false, true] {
            let db = Database::open_in_memory().unwrap();
            let mut s = ThoughtSignatureStore::new(8, Some(db.clone()));
            s.note_target(captured, "t", ModelFamily::Grok);
            if restart {
                s = ThoughtSignatureStore::new(8, Some(db.clone()));
            }
            // A private request forgets it for private ones only.
            s.note_target(private, "t", ModelFamily::Other);
            assert_eq!(s.target_family(private, "t"), None);
            assert_eq!(s.target_family(captured, "t"), Some(ModelFamily::Grok));
            assert!(db.get_signature(TARGET_ROWS, "t").unwrap().is_some());

            s.note_target(captured, "t", ModelFamily::Other);
            assert_eq!(s.target_family(captured, "t"), None);
            assert!(db.get_signature(TARGET_ROWS, "t").unwrap().is_none());

            // With nothing learned SQLite is left alone: a row planted behind
            // the store's back stays.
            db.put_signature(TARGET_ROWS, "t", "grok").unwrap();
            s.note_target(captured, "t", ModelFamily::Other);
            assert!(db.get_signature(TARGET_ROWS, "t").unwrap().is_some());

            // It is learned again, and written again.
            s.note_target(captured, "t", ModelFamily::Openai);
            assert_eq!(s.target_family(captured, "t"), Some(ModelFamily::Openai));
            let row = db.get_signature(TARGET_ROWS, "t").unwrap();
            assert_eq!(row.as_deref(), Some("openai"));
        }
        // Without a database too.
        let s = ThoughtSignatureStore::new(8, None);
        s.note_target(captured, "t", ModelFamily::Grok);
        s.note_target(captured, "t", ModelFamily::Other);
        assert_eq!(s.target_family(captured, "t"), None);
    }

    #[test]
    fn blob_records_outlive_a_restart_and_an_eviction_unless_private() {
        let db = Database::open_in_memory().unwrap();
        let (captured, private) = (SignatureNamespace::Captured, SignatureNamespace::Private);
        let s = ThoughtSignatureStore::new(1, Some(db.clone()));
        for (blob, family) in [("a", ModelFamily::Grok), ("b", ModelFamily::Claude)] {
            s.record_blob(captured, family, blob).unwrap();
        }
        s.record_blob(private, ModelFamily::Openai, "p").unwrap();
        s.record_blob(captured, ModelFamily::Other, "o").unwrap();
        assert!(s.is_empty(), "no signature was captured");
        let fresh = ThoughtSignatureStore::new(1, Some(db.clone()));
        for (what, s) in [("evicted", &s), ("restarted", &fresh)] {
            assert_eq!(s.blob_family(captured, "a"), Some(ModelFamily::Grok));
            assert_eq!(s.blob_family(captured, "b"), Some(ModelFamily::Claude));
            for blob in ["p", "o", "unknown"] {
                assert_eq!(s.blob_family(captured, blob), None, "{what} {blob}");
            }
            assert_eq!(s.blob_family(private, "a"), None, "{what}");
        }
        assert_eq!(s.blob_family(private, "p"), Some(ModelFamily::Openai));
        assert_eq!(fresh.blob_family(private, "p"), None);
        assert!(db.get_signature("openai", "p").unwrap().is_none());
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
