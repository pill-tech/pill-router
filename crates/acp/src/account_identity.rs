//! Non-secret identity metadata of a signed-in account, kept in the account
//! meta next to the Cloud Code project and the provider organization:
//!
//! - [`META_EMAIL`]: the signed-in identity's email, when the provider shared
//!   it (an OIDC `email` claim, the token response, or Google's userinfo).
//! - [`META_WORKSPACE_DOMAIN`]: the Google Workspace domain (`hd`) of an
//!   Antigravity sign-in. An account signed in before it was kept has none
//!   until its next sign-in; [`health_domain`] then goes by the email.
//! - [`META_WORKSPACE_TIER_PENDING`]: until when a freshly signed-in
//!   Workspace account whose plan still reads as free is shown as pending
//!   (Google can take a moment to report a new Workspace entitlement).
//!
//! Both are operator metadata: never logged, and never outside the control
//! plane (no data-plane header, capability listing or activity summary). The
//! email is for the portal's account list only. The domain is also what
//! account health groups Workspace seats by, so it is kept in
//! `account_health` and shown with an account's health and in the detail of
//! its events. Of an email, [`health_domain`] gives account health the domain
//! part alone.

use chrono::{DateTime, Duration, Utc};
use pill_router_core::quota::is_workspace_plan_tier;
use pill_router_core::{CoreResult, Database};

/// Account meta key holding the signed-in identity's email.
pub const META_EMAIL: &str = "email";
/// Account meta key holding the Google Workspace domain (`hd`) of an
/// Antigravity sign-in. Written at sign-in only, and never from the email:
/// read it through [`health_domain`] to cover accounts that have none.
pub const META_WORKSPACE_DOMAIN: &str = "workspace_domain";
/// Account meta key holding until when (RFC 3339) a just-signed-in Workspace
/// account's free-looking plan is still being read.
pub const META_WORKSPACE_TIER_PENDING: &str = "workspace_tier_pending_until";
/// How long a Workspace account's plan reads as pending after sign-in.
pub const WORKSPACE_TIER_PENDING_SECS: i64 = 120;

/// Whether a plan tier names no paid plan: blank, `free` or `free-tier`.
pub fn is_unpaid_plan(tier: Option<&str>) -> bool {
    let t = tier
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_");
    matches!(t.as_str(), "" | "free" | "free_tier")
}

/// A plausible email address (trimmed, one `@` with text on both sides, no
/// whitespace, at most 320 bytes), else `None`.
pub fn clean_email(raw: &str) -> Option<String> {
    let e = raw.trim();
    let (local, domain) = e.split_once('@')?;
    let plausible = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && e.len() <= 320
        && !e.chars().any(char::is_whitespace);
    plausible.then(|| e.to_string())
}

/// A plausible Workspace domain (trimmed, lowercased, a dot inside, only
/// domain characters), else `None`.
pub fn clean_domain(raw: &str) -> Option<String> {
    let d = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let plausible = d.len() <= 253
        && d.contains('.')
        && !d.starts_with('.')
        && d.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    plausible.then_some(d)
}

/// The account's stored email, if any.
pub fn account_email(db: &Database, account_id: &str) -> Option<String> {
    db.account_meta(account_id, META_EMAIL)
        .ok()
        .flatten()
        .and_then(|e| clean_email(&e))
}

/// The Workspace domain account health counts an Antigravity account on
/// `plan_tier` under: the stored [`META_WORKSPACE_DOMAIN`], else, for a
/// Workspace plan (`ws-*`) only, the domain of the stored email. Derived on
/// every read and never stored as the account's own, so the domain Google
/// names at a later sign-in takes over.
///
/// An email on a secondary domain or an alias can name another domain than
/// Google does: such an account stands apart from its domain until then.
pub fn health_domain(
    db: &Database,
    account_id: &str,
    plan_tier: &str,
) -> CoreResult<Option<String>> {
    let hosted = db
        .account_meta(account_id, META_WORKSPACE_DOMAIN)?
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty());
    if hosted.is_some() || !is_workspace_plan_tier(plan_tier) {
        return Ok(hosted);
    }
    Ok(db
        .account_meta(account_id, META_EMAIL)?
        .and_then(|e| clean_email(&e))
        .and_then(|e| clean_domain(e.split_once('@')?.1)))
}

/// Mark a just-signed-in Workspace account's plan as pending until
/// [`WORKSPACE_TIER_PENDING_SECS`] after `now`.
pub fn mark_workspace_tier_pending(
    db: &Database,
    account_id: &str,
    now: DateTime<Utc>,
) -> CoreResult<()> {
    let until = now + Duration::seconds(WORKSPACE_TIER_PENDING_SECS);
    db.set_account_meta(account_id, META_WORKSPACE_TIER_PENDING, &until.to_rfc3339())
}

/// When the account's pending mark runs out, if it has a readable one.
fn pending_until(db: &Database, account_id: &str) -> Option<DateTime<Utc>> {
    let raw = db
        .account_meta(account_id, META_WORKSPACE_TIER_PENDING)
        .ok()
        .flatten()?;
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Whether the account's plan is still being read: a pending mark that has
/// not run out, while the plan (`plan_tier`) still reads as unpaid.
pub fn workspace_tier_pending(
    db: &Database,
    account_id: &str,
    plan_tier: &str,
    now: DateTime<Utc>,
) -> bool {
    is_unpaid_plan(Some(plan_tier)) && pending_until(db, account_id).is_some_and(|u| u > now)
}

/// Drop the pending mark once a poll reads a paid plan, or once it has run
/// out (or cannot be read). Nothing to do without a mark.
pub fn settle_workspace_tier_pending(
    db: &Database,
    account_id: &str,
    polled_plan: Option<&str>,
    now: DateTime<Utc>,
) -> CoreResult<()> {
    if db
        .account_meta(account_id, META_WORKSPACE_TIER_PENDING)?
        .is_none()
    {
        return Ok(());
    }
    let paid = !is_unpaid_plan(polled_plan);
    let expired = pending_until(db, account_id).is_none_or(|u| u <= now);
    if paid || expired {
        db.delete_account_meta(account_id, META_WORKSPACE_TIER_PENDING)?;
    }
    Ok(())
}

/// Clear the pending mark unconditionally.
pub fn clear_workspace_tier_pending(db: &Database, account_id: &str) {
    if let Err(e) = db.delete_account_meta(account_id, META_WORKSPACE_TIER_PENDING) {
        tracing::debug!(account = %account_id, error = %e, "could not clear the pending plan mark");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpaid_plans() {
        for t in [None, Some(""), Some(" "), Some("free"), Some("free-tier")] {
            assert!(is_unpaid_plan(t), "{t:?}");
        }
        assert!(is_unpaid_plan(Some("FREE_TIER")));
        for t in [
            "ws-gemini-teams-premium-tier",
            "g1-pro-tier",
            "standard-tier",
        ] {
            assert!(!is_unpaid_plan(Some(t)), "{t}");
        }
    }

    #[test]
    fn emails_and_domains_are_checked() {
        assert_eq!(
            clean_email(" person@example.invalid ").as_deref(),
            Some("person@example.invalid")
        );
        for bad in [
            "",
            "person",
            "@example.invalid",
            "person@",
            "a b@example.invalid",
            "a@b@c",
        ] {
            assert_eq!(clean_email(bad), None, "{bad}");
        }
        assert_eq!(
            clean_domain("Workspace.Example.Invalid").as_deref(),
            Some("workspace.example.invalid")
        );
        for bad in [
            "",
            "localhost",
            ".example.invalid",
            "a b.invalid",
            "x/y.invalid",
        ] {
            assert_eq!(clean_domain(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_health_domain_is_the_stored_one_else_a_workspace_emails() {
        const WS: &str = "ws-gemini-teams-premium-tier";
        let domain = |hosted: Option<&str>, email: Option<&str>, plan: &str| {
            let db = Database::open_in_memory().unwrap();
            let provider = pill_router_core::SubscriptionProvider::Antigravity;
            db.upsert_account("ag-1", provider, "", "active").unwrap();
            for (key, value) in [(META_WORKSPACE_DOMAIN, hosted), (META_EMAIL, email)] {
                if let Some(v) = value {
                    db.set_account_meta("ag-1", key, v).unwrap();
                }
            }
            let got = health_domain(&db, "ag-1", plan).unwrap();
            // Derived on read: the stored identity stays as it was.
            let stored = |key| db.account_meta("ag-1", key).unwrap();
            assert_eq!(stored(META_WORKSPACE_DOMAIN).as_deref(), hosted);
            assert_eq!(stored(META_EMAIL).as_deref(), email);
            got
        };
        let mail = Some("person@mail.example.com");
        // The stored domain wins, on any plan.
        for plan in [WS, "g1-ultra-tier", ""] {
            assert_eq!(
                domain(Some(" Example.COM "), mail, plan).as_deref(),
                Some("example.com"),
                "{plan}"
            );
        }
        // Without one, or with a blank one, the email's: on a Workspace plan
        // only.
        for hosted in [None, Some(""), Some("  ")] {
            for plan in [WS, "WS_gemini_teams_standard"] {
                assert_eq!(
                    domain(hosted, Some(" Person@Mail.Example.COM "), plan).as_deref(),
                    Some("mail.example.com"),
                    "{hosted:?} {plan}"
                );
            }
            for plan in ["g1-ultra-tier", "free-tier", ""] {
                assert_eq!(domain(hosted, mail, plan), None, "{hosted:?} {plan}");
            }
        }
        for bad in [
            None,
            Some(""),
            Some("  "),
            Some("person"),
            Some("person@"),
            Some("@example.com"),
            Some("person@localhost"),
            Some("person@example.com@example.org"),
            Some("a person@example.com"),
            Some("person@exa_mple.com"),
        ] {
            assert_eq!(domain(None, bad, WS), None, "{bad:?}");
        }
    }
}
