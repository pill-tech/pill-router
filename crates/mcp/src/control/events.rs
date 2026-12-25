//! The activity event log, read side (`events_recent`, `GET /api/events`).

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use pill_router_core::SubscriptionProvider;
use pill_router_core::events::{ActivityEventKind, ActivityQuery};
use pill_router_core::times::plausible_time;

use super::{ControlError, ControlPlane, opt_arg};

/// Events returned when no `limit` is given.
pub const DEFAULT_EVENTS_LIMIT: i64 = 50;
/// Most events one call returns.
pub const MAX_EVENTS_LIMIT: i64 = 200;

/// An optional integer argument, given as a JSON number or a numeric string
/// (query strings carry every value as text).
pub(super) fn int_arg(args: &Value, name: &str) -> Result<Option<i64>, ControlError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| ControlError::Invalid(format!("`{name}` must be a whole number"))),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| ControlError::Invalid(format!("`{name}` must be a whole number"))),
        Some(_) => Err(ControlError::Invalid(format!(
            "`{name}` must be a whole number"
        ))),
    }
}

/// An optional non-blank string argument.
fn text_arg(args: &Value, name: &str) -> Result<Option<String>, ControlError> {
    Ok(opt_arg::<String>(args, name)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

impl ControlPlane {
    /// Recent activity events, newest first, with optional filters
    /// (`kind`, `account_id`, `provider`, `since`) and paging (`before_id`).
    pub async fn events_recent(&self, args: Value) -> Result<Value, ControlError> {
        let limit = int_arg(&args, "limit")?
            .unwrap_or(DEFAULT_EVENTS_LIMIT)
            .clamp(1, MAX_EVENTS_LIMIT);
        let kind = match text_arg(&args, "kind")? {
            None => None,
            Some(k) => Some(ActivityEventKind::parse(&k).ok_or_else(|| {
                ControlError::Invalid(format!(
                    "`kind` must be one of {}",
                    ActivityEventKind::ALL
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?),
        };
        // Stored under the canonical name: anything else would only ever
        // match nothing, so it is refused like an unknown `kind`.
        let provider = match text_arg(&args, "provider")? {
            None => None,
            Some(p) => Some(
                p.parse::<SubscriptionProvider>()
                    .map(|p| p.as_str().to_string())
                    .map_err(|_| {
                        ControlError::Invalid(format!(
                            "`provider` must be one of {}",
                            SubscriptionProvider::ALL
                                .iter()
                                .map(|p| p.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    })?,
            ),
        };
        let since = match text_arg(&args, "since")? {
            None => None,
            Some(s) => {
                let t = DateTime::parse_from_rfc3339(&s).map_err(|_| {
                    ControlError::Invalid(
                        "`since` must be a timestamp like 2026-12-01T00:00:00Z".into(),
                    )
                })?;
                // Compared as text: `+10000-...` sorts before every event.
                let t = plausible_time(t.with_timezone(&Utc))
                    .ok_or_else(|| ControlError::Invalid("`since` is out of range".into()))?;
                Some(t)
            }
        };
        let before_id = int_arg(&args, "before_id")?;
        if before_id.is_some_and(|b| b < 1) {
            return Err(ControlError::Invalid(
                "`before_id` must be a positive event id".into(),
            ));
        }
        let page = self.db.query_activity_events(&ActivityQuery {
            limit: limit as usize,
            kind,
            account_id: text_arg(&args, "account_id")?,
            provider,
            since,
            before_id,
        })?;
        Ok(json!({
            "events": page.events,
            "has_more": page.has_more,
            "next_before_id": page.next_before_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_arg_accepts_numbers_and_numeric_strings() {
        let v = json!({"a": 5, "b": " 7 ", "c": "", "d": "x", "e": 1.5, "f": true});
        assert_eq!(int_arg(&v, "a").unwrap(), Some(5));
        assert_eq!(int_arg(&v, "b").unwrap(), Some(7));
        assert_eq!(int_arg(&v, "c").unwrap(), None);
        assert_eq!(int_arg(&v, "missing").unwrap(), None);
        for bad in ["d", "e", "f"] {
            assert!(int_arg(&v, bad).is_err(), "{bad}");
        }
    }
}
