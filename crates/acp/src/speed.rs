//! Speed on harness sessions, through the ACP `speed` session config
//! option category (ACP "Session Config Options": a `boolean` option where
//! `true` is the faster setting, or a `select` listing speeds slowest
//! first). `codex-acp` offers it as `fast-mode`: from 2.8.0 a boolean (sent
//! to a client without boolean options, as this router, as an `off`/`on`
//! select), and from 2.16.0 an `off`/`fast`/`ultrafast` select (each value
//! listed only when the model and plan offer it). `claude-agent-acp`
//! offers it as `fast` (0.109.0 and later), an `off`/`on` select here.
//!
//! The router sets it on `codex-acp` and `claude-agent-acp` sessions (see
//! the bind in [`crate::router`]). `claude-agent-acp`'s set reply is not
//! the last word: it answers with the value asked for, and when Claude
//! Code then refuses fast mode (no usage credits, out of credits) it turns
//! the option off in a later `config_option_update` (after a "Fast mode
//! turned off" `notice`). [`update_speed`] reads such an update; the
//! router and the bridge treat one that reads slower as the speed the
//! session runs at (see [`slower`]).
//!
//! A requested canonical speed the option does not offer runs at standard;
//! a session without the option runs as the harness starts it, reported as
//! standard. The router never sets the option unless a speed was asked for.

use pill_router_core::catalog::{CANONICAL_SPEEDS, HarnessSpeeds};
use serde_json::{Value, json};

/// The canonical standard speed.
pub const STANDARD: &str = "standard";

/// The session's `speed` config option: the first `configOptions` entry
/// with `category: "speed"` (matched on the category only: option ids are
/// the agent's own).
pub fn speed_option(session: &Value) -> Option<&Value> {
    session
        .get("configOptions")?
        .as_array()?
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("speed"))
}

fn is_boolean(opt: &Value) -> bool {
    opt.get("type").and_then(Value::as_str) == Some("boolean")
}

/// The canonical speed one value of a speed option stands for: a boolean
/// is fast when `true`; select values `off`/`standard`/`default` are
/// standard, `on`/`fast`/`priority` fast, and the other canonical names
/// themselves. Anything else is no known speed.
pub fn value_speed(v: &Value) -> Option<&'static str> {
    match v {
        Value::Bool(true) => Some("fast"),
        Value::Bool(false) => Some(STANDARD),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "off" | "standard" | "default" => Some(STANDARD),
            "on" | "fast" | "priority" => Some("fast"),
            other => CANONICAL_SPEEDS.iter().copied().find(|c| *c == other),
        },
        _ => None,
    }
}

/// `(value, canonical speed)` of each value a speed option can be set to,
/// in the option's order; a boolean option offers `false` and `true`.
fn offered(opt: &Value) -> Vec<(Value, &'static str)> {
    if is_boolean(opt) {
        return vec![(json!(false), STANDARD), (json!(true), "fast")];
    }
    crate::router::config_option_values(opt)
        .into_iter()
        .filter_map(|v| value_speed(&json!(v)).map(|s| (json!(v), s)))
        .collect()
}

/// The speed a session's option currently runs at (`None`: no option, or
/// a current value of no known speed).
pub fn current_speed(session: &Value) -> Option<&'static str> {
    speed_option(session)
        .and_then(|o| o.get("currentValue"))
        .and_then(value_speed)
}

/// What a session's speed option offers, for `/v1/capabilities`: `None`
/// without one. Standard is always included (it is what the harness runs
/// when the option is left alone).
pub fn offer(session: &Value) -> Option<HarnessSpeeds> {
    let opt = speed_option(session)?;
    let have: Vec<&'static str> = offered(opt).into_iter().map(|(_, s)| s).collect();
    let speeds = CANONICAL_SPEEDS
        .iter()
        .filter(|c| **c == STANDARD || have.contains(c))
        .map(|c| c.to_string())
        .collect();
    Some(HarnessSpeeds {
        speeds,
        default_speed: current_speed(session).map(str::to_string),
    })
}

/// What to do on a new harness session for a requested speed.
#[derive(Debug, Clone, PartialEq)]
pub enum SpeedSelect {
    /// Send nothing: the session runs at this speed already, or has no
    /// speed option (standard).
    Keep(&'static str),
    /// `session/set_config_option` with these params' `configId` and
    /// `value` (plus `type: "boolean"` for a boolean option), to run at
    /// `speed`.
    Set {
        config_id: String,
        value: Value,
        boolean: bool,
        speed: &'static str,
    },
}

/// How to run a session (its `session/new` result, or the options after
/// its model was selected) at `requested`: the option's value for that
/// speed when it offers one, else its standard value. Without a speed
/// option, or one with no id or no value for the speed to set, nothing is
/// sent and the session counts as standard.
///
/// `options_current` is false when the options may be another model's (a
/// legacy `session/set_model` answers without them): their current value
/// then says nothing about the routed model, so the set is always sent and
/// its answer decides the speed.
pub fn select(session: &Value, requested: &'static str, options_current: bool) -> SpeedSelect {
    let Some(opt) = speed_option(session) else {
        return SpeedSelect::Keep(STANDARD);
    };
    let values = offered(opt);
    let target = if values.iter().any(|(_, s)| *s == requested) {
        requested
    } else {
        STANDARD
    };
    if options_current && current_speed(session) == Some(target) {
        return SpeedSelect::Keep(target);
    }
    let (Some(config_id), Some((value, _))) = (
        opt.get("id").and_then(Value::as_str),
        values.into_iter().find(|(_, s)| *s == target),
    ) else {
        return SpeedSelect::Keep(STANDARD);
    };
    SpeedSelect::Set {
        config_id: config_id.to_string(),
        value,
        boolean: is_boolean(opt),
        speed: target,
    }
}

/// `session/set_config_option` params for a [`SpeedSelect::Set`].
pub fn set_params(session_id: &str, config_id: &str, value: &Value, boolean: bool) -> Value {
    let mut p = json!({"sessionId": session_id, "configId": config_id, "value": value});
    if boolean {
        p["type"] = json!("boolean");
    }
    p
}

/// The speed a session runs at after `set_config_option` answered with
/// `result` (the complete `configOptions`): its speed option's current
/// value, else (an answer without it) `asked`. A current value of no
/// known speed counts as standard.
pub fn after_set(result: &Value, asked: &'static str) -> &'static str {
    match speed_option(result) {
        Some(_) => current_speed(result).unwrap_or(STANDARD),
        None if result.get("configOptions").is_some() => STANDARD,
        None => asked,
    }
}

/// The speed a `config_option_update` (`params.update`, carrying the
/// session's complete `configOptions`) says the session runs at: its speed
/// option's current value (standard when that names no known speed, or
/// when the list holds no speed option any more). `None` for any other
/// update.
pub fn update_speed(update: &Value) -> Option<&'static str> {
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("config_option_update") {
        return None;
    }
    update.get("configOptions")?.as_array()?;
    Some(after_set(update, STANDARD))
}

/// Whether canonical speed `a` is slower than `b` (both canonical).
pub fn slower(a: &str, b: &str) -> bool {
    let rank = |s: &str| CANONICAL_SPEEDS.iter().position(|c| *c == s);
    matches!((rank(a), rank(b)), (Some(x), Some(y)) if x < y)
}

/// Whether `update` is an ACP `notice` session update: a live message for
/// the user that is never reply text or history.
pub fn is_notice(update: &Value) -> bool {
    update.get("sessionUpdate").and_then(Value::as_str) == Some("notice")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex(current: &str, values: &[&str]) -> Value {
        let options: Vec<Value> = values
            .iter()
            .map(|v| json!({"value": v, "name": v}))
            .collect();
        json!({"sessionId": "s", "configOptions": [
            {"id": "model", "category": "model", "type": "select", "currentValue": "m",
             "options": [{"value": "m", "name": "m"}]},
            {"id": "fast-mode", "name": "Speed", "category": "speed", "type": "select",
             "currentValue": current, "options": options}
        ]})
    }

    fn claude_bool(current: bool) -> Value {
        json!({"sessionId": "s", "configOptions": [
            {"id": "fast", "name": "Fast mode", "category": "speed", "type": "boolean",
             "currentValue": current}
        ]})
    }

    #[test]
    fn select_maps_each_harness_shape() {
        let c = codex("off", &["off", "fast", "ultrafast"]);
        assert_eq!(
            select(&c, "fast", true),
            SpeedSelect::Set {
                config_id: "fast-mode".into(),
                value: json!("fast"),
                boolean: false,
                speed: "fast"
            }
        );
        assert_eq!(
            select(&c, "ultrafast", true),
            SpeedSelect::Set {
                config_id: "fast-mode".into(),
                value: json!("ultrafast"),
                boolean: false,
                speed: "ultrafast"
            }
        );
        // Flex is not offered: standard, already set.
        assert_eq!(select(&c, "flex", true), SpeedSelect::Keep(STANDARD));
        assert_eq!(select(&c, "standard", true), SpeedSelect::Keep(STANDARD));
        // Ultrafast not on this plan: standard.
        let fast_only = codex("off", &["off", "fast"]);
        assert_eq!(
            select(&fast_only, "ultrafast", true),
            SpeedSelect::Keep(STANDARD)
        );
        // A session that starts fast is set back for a requested standard.
        let starts_fast = codex("fast", &["off", "fast"]);
        assert_eq!(
            select(&starts_fast, "standard", true),
            SpeedSelect::Set {
                config_id: "fast-mode".into(),
                value: json!("off"),
                boolean: false,
                speed: STANDARD
            }
        );
        assert_eq!(
            select(&starts_fast, "fast", true),
            SpeedSelect::Keep("fast")
        );
        // claude-agent-acp's select fallback.
        let claude = json!({"configOptions": [{"id": "fast", "category": "speed",
            "type": "select", "currentValue": "off",
            "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}]});
        assert_eq!(
            select(&claude, "fast", true),
            SpeedSelect::Set {
                config_id: "fast".into(),
                value: json!("on"),
                boolean: false,
                speed: "fast"
            }
        );
        assert_eq!(
            select(&claude, "ultrafast", true),
            SpeedSelect::Keep(STANDARD)
        );
        // A boolean option.
        assert_eq!(
            select(&claude_bool(false), "fast", true),
            SpeedSelect::Set {
                config_id: "fast".into(),
                value: json!(true),
                boolean: true,
                speed: "fast"
            }
        );
        assert_eq!(
            select(&claude_bool(true), "fast", true),
            SpeedSelect::Keep("fast")
        );
    }

    #[test]
    fn stale_options_always_send_the_set() {
        // After a legacy `session/set_model` the options may be another
        // model's: their current value is no reason to send nothing.
        let starts_fast = codex("fast", &["off", "fast"]);
        assert_eq!(
            select(&starts_fast, "fast", false),
            SpeedSelect::Set {
                config_id: "fast-mode".into(),
                value: json!("fast"),
                boolean: false,
                speed: "fast"
            }
        );
        let off = codex("off", &["off", "fast"]);
        assert_eq!(
            select(&off, "standard", false),
            SpeedSelect::Set {
                config_id: "fast-mode".into(),
                value: json!("off"),
                boolean: false,
                speed: STANDARD
            }
        );
        // Without an option there is still nothing to set: standard.
        assert_eq!(
            select(&json!({"sessionId": "s"}), "fast", false),
            SpeedSelect::Keep(STANDARD)
        );
    }

    #[test]
    fn no_speed_option_is_standard() {
        assert_eq!(
            select(&json!({"sessionId": "s"}), "fast", true),
            SpeedSelect::Keep(STANDARD)
        );
        // Matched on the category only: an option with the id `speed` but
        // another category is not it.
        let other = json!({"configOptions": [{"id": "speed", "category": "model_config",
            "type": "select", "currentValue": "off",
            "options": [{"value": "off", "name": "Off"}, {"value": "fast", "name": "Fast"}]}]});
        assert_eq!(select(&other, "fast", true), SpeedSelect::Keep(STANDARD));
        assert_eq!(offer(&other), None);
        // No id to set it by.
        let no_id = json!({"configOptions": [{"category": "speed", "type": "select",
            "currentValue": "off", "options": [{"value": "fast", "name": "Fast"}]}]});
        assert_eq!(select(&no_id, "fast", true), SpeedSelect::Keep(STANDARD));
    }

    #[test]
    fn set_params_and_the_answer() {
        assert_eq!(
            set_params("s", "fast", &json!(true), true),
            json!({"sessionId": "s", "configId": "fast", "type": "boolean", "value": true})
        );
        assert_eq!(
            set_params("s", "fast-mode", &json!("fast"), false),
            json!({"sessionId": "s", "configId": "fast-mode", "value": "fast"})
        );
        assert_eq!(after_set(&codex("fast", &["off", "fast"]), "fast"), "fast");
        // The harness kept it off.
        assert_eq!(after_set(&codex("off", &["off", "fast"]), "fast"), STANDARD);
        // A full list without the option any more: standard.
        assert_eq!(after_set(&json!({"configOptions": []}), "fast"), STANDARD);
        // No list in the answer: what was asked.
        assert_eq!(after_set(&json!({}), "fast"), "fast");
    }

    #[test]
    fn config_option_updates_say_the_speed_they_read() {
        let upd =
            |opts: Value| json!({"sessionUpdate": "config_option_update", "configOptions": opts});
        let claude = |current: &str| {
            json!([{"id": "fast", "category": "speed", "type": "select", "currentValue": current,
                "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]}])
        };
        assert_eq!(update_speed(&upd(claude("off"))), Some(STANDARD));
        assert_eq!(update_speed(&upd(claude("on"))), Some("fast"));
        assert_eq!(
            update_speed(&upd(
                json!([{"id": "fast", "category": "speed", "type": "boolean",
                "currentValue": false}])
            )),
            Some(STANDARD)
        );
        // The option is gone (a model without fast mode): standard.
        assert_eq!(update_speed(&upd(json!([]))), Some(STANDARD));
        // Not a config option update, or no list.
        assert_eq!(
            update_speed(&json!({"sessionUpdate": "agent_message_chunk"})),
            None
        );
        assert_eq!(
            update_speed(&json!({"sessionUpdate": "config_option_update"})),
            None
        );
        assert!(slower(STANDARD, "fast"));
        assert!(slower("fast", "ultrafast"));
        assert!(!slower("fast", "fast"));
        assert!(!slower("fast", STANDARD));
        assert!(!slower("turbo", "fast"));
        assert!(is_notice(
            &json!({"sessionUpdate": "notice", "severity": "warning", "title": "t"})
        ));
        assert!(!is_notice(&json!({"sessionUpdate": "agent_message_chunk"})));
    }

    #[test]
    fn offer_lists_speeds_slowest_first_with_the_start_speed() {
        assert_eq!(
            offer(&codex("off", &["off", "fast", "ultrafast"])),
            Some(HarnessSpeeds {
                speeds: vec!["standard".into(), "fast".into(), "ultrafast".into()],
                default_speed: Some("standard".into()),
            })
        );
        assert_eq!(
            offer(&claude_bool(true)),
            Some(HarnessSpeeds {
                speeds: vec!["standard".into(), "fast".into()],
                default_speed: Some("fast".into()),
            })
        );
        assert_eq!(offer(&json!({"sessionId": "s"})), None);
        assert_eq!(value_speed(&json!("Priority")), Some("fast"));
        assert_eq!(value_speed(&json!("turbo")), None);
        assert_eq!(value_speed(&json!(3)), None);
    }
}
