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

pub struct ThoughtSignatureStore {
    lru: Mutex<LruCache<Key, String>>,
    db: Option<Database>,
}

impl ThoughtSignatureStore {
    pub fn new(capacity: usize, db: Option<Database>) -> Self {
        Self {
            lru: Mutex::new(LruCache::new(
                NonZeroUsize::new(capacity.max(1)).expect("non-zero"),
            )),
            db,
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
        self.lru.lock().put(
            Key {
                ns,
                family,
                key: content_key.to_string(),
            },
            signature.to_string(),
        );
        if ns == SignatureNamespace::Captured {
            if let Some(db) = &self.db {
                db.put_signature(family.as_str(), content_key, signature)?;
            }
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
        if ns == SignatureNamespace::Captured {
            if let Some(db) = &self.db {
                if let Some(sig) = db.get_signature(family.as_str(), content_key)? {
                    self.lru.lock().put(k, sig.clone());
                    return Ok(Some(sig));
                }
            }
        }
        Ok(None)
    }

    /// Which family produced `signature` for `content_key`, if it is known.
    /// Used to strip foreign-family signatures before forwarding a request.
    pub fn producing_family(
        &self,
        ns: SignatureNamespace,
        content_key: &str,
        signature: &str,
    ) -> Option<ModelFamily> {
        let g = self.lru.lock();
        for family in [
            ModelFamily::Claude,
            ModelFamily::Gemini,
            ModelFamily::Openai,
        ] {
            let k = Key {
                ns,
                family,
                key: content_key.to_string(),
            };
            if g.peek(&k).is_some_and(|s| s == signature) {
                return Some(family);
            }
        }
        None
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
}
