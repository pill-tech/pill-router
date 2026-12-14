//! Provider organization of each account, for org-aware warm failover.
//!
//! Anthropic shares a prompt cache across the seats of one organization: a
//! session that fails over to another seat of the same organization keeps
//! its warm cache, while a move to a different organization starts cold.
//! The board mirrors the `provider_org_ref` account meta in memory so the
//! router can prefer same-organization seats without touching storage.

use parking_lot::RwLock;
use std::collections::HashMap;

use crate::error::CoreResult;
use crate::storage::Database;

/// Account meta key holding the provider organization / workspace id.
pub const META_ORG_REF: &str = "provider_org_ref";

/// The live provider organization of every account whose organization is known.
#[derive(Debug, Default)]
pub struct OrgBoard {
    map: RwLock<HashMap<String, String>>,
}

impl OrgBoard {
    pub fn new() -> Self {
        Self::default()
    }

    /// The account's organization reference, when known.
    pub fn get(&self, account_id: &str) -> Option<String> {
        self.map.read().get(account_id).cloned()
    }

    /// Record an account's organization reference (trimmed). A blank value
    /// is ignored and leaves any known organization in place.
    pub fn set(&self, account_id: impl Into<String>, org_ref: impl Into<String>) {
        let org_ref = org_ref.into();
        let org_ref = org_ref.trim();
        if org_ref.is_empty() {
            return;
        }
        self.map
            .write()
            .insert(account_id.into(), org_ref.to_string());
    }

    pub fn remove(&self, account_id: &str) {
        self.map.write().remove(account_id);
    }

    /// How many accounts have a known organization.
    pub fn len(&self) -> usize {
        self.map.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Replace the board with the organizations `db` stores. Returns how many
    /// accounts have a known organization.
    pub fn restore_from_db(&self, db: &Database) -> CoreResult<usize> {
        let rows = db.list_account_meta_by_key(META_ORG_REF)?;
        let mut g = self.map.write();
        g.clear();
        for (id, org) in rows {
            let org = org.trim();
            if !org.is_empty() {
                g.insert(id, org.to_string());
            }
        }
        Ok(g.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_remove_and_blank_values() {
        let board = OrgBoard::new();
        assert!(board.is_empty());
        board.set("a", "  org-1  ");
        assert_eq!(board.get("a").as_deref(), Some("org-1"));
        // Blank values never clear or overwrite a known organization.
        board.set("a", "   ");
        board.set("a", "");
        assert_eq!(board.get("a").as_deref(), Some("org-1"));
        board.set("b", "\t");
        assert_eq!(board.get("b"), None);
        board.set(String::from("a"), String::from("org-2"));
        assert_eq!(board.get("a").as_deref(), Some("org-2"));
        assert_eq!(board.len(), 1);
        board.remove("a");
        assert_eq!(board.get("a"), None);
        board.remove("never-set");
        assert!(board.is_empty());
    }

    #[test]
    fn restores_from_storage() {
        let db = Database::open_in_memory().unwrap();
        db.set_account_meta("x", META_ORG_REF, "org-1").unwrap();
        db.set_account_meta("y", META_ORG_REF, " org-2 ").unwrap();
        db.set_account_meta("z", META_ORG_REF, "  ").unwrap();
        db.set_account_meta("x", "other_key", "ignored").unwrap();
        let board = OrgBoard::new();
        board.set("stale", "org-9");
        assert_eq!(board.restore_from_db(&db).unwrap(), 2);
        assert_eq!(board.get("x").as_deref(), Some("org-1"));
        assert_eq!(board.get("y").as_deref(), Some("org-2"));
        assert_eq!(board.get("z"), None);
        assert_eq!(board.get("stale"), None);
    }
}
