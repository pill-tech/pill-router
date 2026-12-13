//! Per-account routing priority: an operator's say in which accounts serve
//! first, which are kept back, and which take no traffic at all.
//!
//! Priorities are sparse: only accounts set to something other than
//! [`RoutingPriority::Normal`] are stored (in memory and in SQLite).

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::error::CoreResult;
use crate::storage::Database;

/// How eagerly the router draws on an account.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RoutingPriority {
    /// Served before every `Normal` account of its tier.
    UseFirst,
    #[default]
    Normal,
    /// Served only after every `UseFirst` and `Normal` account of its tier.
    SaveForLast,
    /// Takes no traffic (skipped as `RESTING`); its quota stays untouched.
    Rest,
}

impl RoutingPriority {
    pub const ALL: [RoutingPriority; 4] = [
        RoutingPriority::UseFirst,
        RoutingPriority::Normal,
        RoutingPriority::SaveForLast,
        RoutingPriority::Rest,
    ];

    /// Wire name (`use_first`, `normal`, `save_for_last`, `rest`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            RoutingPriority::UseFirst => "use_first",
            RoutingPriority::Normal => "normal",
            RoutingPriority::SaveForLast => "save_for_last",
            RoutingPriority::Rest => "rest",
        }
    }

    /// Parse a wire name (trimmed, case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// Plain-English label for people.
    pub const fn plain_label(&self) -> &'static str {
        match self {
            RoutingPriority::UseFirst => "Use first",
            RoutingPriority::Normal => "Normal",
            RoutingPriority::SaveForLast => "Save for last",
            RoutingPriority::Rest => "Rest",
        }
    }

    pub const fn is_rest(&self) -> bool {
        matches!(self, RoutingPriority::Rest)
    }

    /// Ordering band, `0` (served first) to `3` (never served).
    pub const fn band(&self) -> u8 {
        match self {
            RoutingPriority::UseFirst => 0,
            RoutingPriority::Normal => 1,
            RoutingPriority::SaveForLast => 2,
            RoutingPriority::Rest => 3,
        }
    }
}

impl std::fmt::Display for RoutingPriority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The live routing priority of every account (sparse: absent = `Normal`).
#[derive(Debug, Default)]
pub struct PriorityBoard {
    map: RwLock<HashMap<String, RoutingPriority>>,
}

impl PriorityBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, account_id: &str) -> RoutingPriority {
        self.map.read().get(account_id).copied().unwrap_or_default()
    }

    /// Set an account's priority; `Normal` removes the entry.
    pub fn set(&self, account_id: &str, priority: RoutingPriority) {
        let mut g = self.map.write();
        if priority == RoutingPriority::Normal {
            g.remove(account_id);
        } else {
            g.insert(account_id.to_string(), priority);
        }
    }

    pub fn remove(&self, account_id: &str) {
        self.map.write().remove(account_id);
    }

    /// Every non-`Normal` priority, by account id.
    pub fn snapshot(&self) -> BTreeMap<String, RoutingPriority> {
        self.map
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Replace the board with what `db` stores. Returns how many accounts
    /// hold a non-`Normal` priority.
    pub fn restore_from_db(&self, db: &Database) -> CoreResult<usize> {
        let rows = db.list_account_routing_priorities()?;
        let mut g = self.map.write();
        g.clear();
        for (id, p) in rows {
            if p != RoutingPriority::Normal {
                g.insert(id, p);
            }
        }
        Ok(g.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_labels_and_bands() {
        for p in RoutingPriority::ALL {
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(json, format!("\"{}\"", p.as_str()));
            assert_eq!(serde_json::from_str::<RoutingPriority>(&json).unwrap(), p);
            assert_eq!(RoutingPriority::parse(p.as_str()), Some(p));
        }
        assert_eq!(RoutingPriority::default(), RoutingPriority::Normal);
        assert_eq!(
            RoutingPriority::parse(" Save_For_Last "),
            Some(RoutingPriority::SaveForLast)
        );
        assert_eq!(RoutingPriority::parse("first"), None);
        assert_eq!(RoutingPriority::parse(""), None);
        assert_eq!(RoutingPriority::UseFirst.plain_label(), "Use first");
        assert_eq!(RoutingPriority::SaveForLast.plain_label(), "Save for last");
        assert!(RoutingPriority::Rest.is_rest());
        assert!(!RoutingPriority::Normal.is_rest());
        let bands: Vec<u8> = RoutingPriority::ALL.iter().map(|p| p.band()).collect();
        assert_eq!(bands, vec![0, 1, 2, 3]);
    }

    #[test]
    fn board_is_sparse_and_restores_from_storage() {
        let db = Database::open_in_memory().unwrap();
        let board = PriorityBoard::new();
        board.set("a", RoutingPriority::UseFirst);
        board.set("b", RoutingPriority::Rest);
        board.set("c", RoutingPriority::Normal);
        assert_eq!(board.get("a"), RoutingPriority::UseFirst);
        assert_eq!(board.get("c"), RoutingPriority::Normal);
        assert_eq!(board.get("zzz"), RoutingPriority::Normal);
        assert_eq!(board.snapshot().len(), 2);
        board.set("a", RoutingPriority::Normal);
        assert_eq!(board.snapshot().len(), 1);
        board.remove("b");
        assert!(board.snapshot().is_empty());

        db.set_account_routing_priority("x", RoutingPriority::SaveForLast)
            .unwrap();
        db.set_account_routing_priority("y", RoutingPriority::Rest)
            .unwrap();
        let fresh = PriorityBoard::new();
        fresh.set("stale", RoutingPriority::UseFirst);
        assert_eq!(fresh.restore_from_db(&db).unwrap(), 2);
        assert_eq!(fresh.get("x"), RoutingPriority::SaveForLast);
        assert_eq!(fresh.get("y"), RoutingPriority::Rest);
        assert_eq!(fresh.get("stale"), RoutingPriority::Normal);
    }
}
