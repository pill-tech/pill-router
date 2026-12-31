//! A Responses client's answer format (`text.format`) on a Chat provider: as
//! the `response_format` its model takes, when the provider's settings say
//! which ([`pill_router_core::config::ParamTransforms::response_format`]).

use std::borrow::Cow;

use pill_router_core::config::ResponseFormat;
use serde_json::{Value, json};

use super::{BuildError, present, str_at};

/// What stands before a schema in the system message, for a model that takes
/// JSON mode alone. It names JSON, which some hosts demand of a JSON mode
/// request, and the final answer, so that the model still calls tools first.
/// A new wording loses every provider's prompt cache once.
const SCHEMA_PROMPT: &str = "When you give your final answer, reply with only a JSON value that \
     matches this JSON Schema, with no other text or code fences:";

/// The most characters of an unknown format type that [`unsent`] gives.
const MAX_TYPE: usize = 40;

/// What a `text.format` asks for.
enum Asked<'v> {
    /// Nothing: plain text.
    Text,
    JsonObject,
    /// The whole format.
    JsonSchema(&'v Value),
    /// A type the router does not know, if it has one.
    Unknown(Option<&'v str>),
}

impl<'v> Asked<'v> {
    /// By the Responses field `text`.
    fn of(text: Option<&'v Value>) -> Self {
        let format = text.and_then(|t| t.get("format"));
        let Some(format) = format.filter(|f| !f.is_null()) else {
            return Asked::Text;
        };
        match str_at(format, "type") {
            Some("text") => Asked::Text,
            Some("json_object") => Asked::JsonObject,
            Some("json_schema") => Asked::JsonSchema(format),
            other => Asked::Unknown(other),
        }
    }
}

/// The type of the format the Responses field `text` asks for that a model
/// taking `takes` is not sent; `None` when nothing is lost. For the log: an
/// unknown type is the client's own text, so it is cut.
pub(crate) fn unsent(text: Option<&Value>, takes: Option<ResponseFormat>) -> Option<String> {
    match Asked::of(text) {
        Asked::Unknown(ty) => Some(ty.unwrap_or("none").chars().take(MAX_TYPE).collect()),
        Asked::JsonObject if takes.is_none() => Some("json_object".into()),
        Asked::JsonSchema(_) if takes.is_none() => Some("json_schema".into()),
        _ => None,
    }
}

/// How a Chat body carries an answer format: not at all by default.
#[derive(Debug, Default)]
pub(super) struct AnswerFormat {
    pub(super) response_format: Option<Value>,
    /// What the system message ends with.
    prompt: Option<String>,
}

impl AnswerFormat {
    /// The format the Responses field `text` asks for, for a model that takes
    /// `takes`. A schema with no name, or one that is no object, is the
    /// client's error: never sent in part.
    pub(super) fn new(
        text: Option<&Value>,
        takes: Option<ResponseFormat>,
    ) -> Result<Self, BuildError> {
        let Some(takes) = takes else {
            return Ok(Self::default());
        };
        let format = match Asked::of(text) {
            Asked::Text | Asked::Unknown(_) => return Ok(Self::default()),
            Asked::JsonObject => {
                return Ok(Self {
                    response_format: Some(json!({"type": "json_object"})),
                    prompt: None,
                });
            }
            Asked::JsonSchema(format) => format,
        };
        let name = str_at(format, "name");
        let schema = format.get("schema").filter(|s| s.is_object());
        let (Some(name), Some(schema)) = (name, schema) else {
            return Err(BuildError::Invalid(
                "`text.format` of type `json_schema` needs a string `name` and an object `schema`"
                    .into(),
            ));
        };
        Ok(match takes {
            ResponseFormat::JsonSchema => {
                let mut wire = json!({"name": name, "schema": schema});
                for k in ["strict", "description"] {
                    if present(format, k) {
                        wire[k] = format[k].clone();
                    }
                }
                Self {
                    response_format: Some(json!({"type": "json_schema", "json_schema": wire})),
                    prompt: None,
                }
            }
            ResponseFormat::JsonObject => Self {
                response_format: Some(json!({"type": "json_object"})),
                prompt: Some(format!("{SCHEMA_PROMPT}\n{schema}")),
            },
        })
    }

    /// The system message's text, given the request's own.
    pub(super) fn system<'s>(&'s self, own: Option<&'s str>) -> Option<Cow<'s, str>> {
        match (own, self.prompt.as_deref()) {
            (own, None) => own.map(Cow::Borrowed),
            (None | Some(""), Some(p)) => Some(Cow::Borrowed(p)),
            (Some(own), Some(p)) => Some(Cow::Owned(format!("{own}\n\n{p}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsent_names_what_is_lost_and_cuts_an_unknown_type() {
        let lost = |format: Value, takes| unsent(Some(&json!({"format": format})), takes);
        let schema = Some(ResponseFormat::JsonSchema);
        let object = Some(ResponseFormat::JsonObject);
        for ty in ["json_schema", "json_object"] {
            assert_eq!(lost(json!({"type": ty}), None).as_deref(), Some(ty));
            assert_eq!(lost(json!({"type": ty}), schema), None);
            assert_eq!(lost(json!({"type": ty}), object), None);
        }
        for takes in [None, schema, object] {
            assert_eq!(unsent(None, takes), None);
            assert_eq!(unsent(Some(&json!({"verbosity": "low"})), takes), None);
            assert_eq!(lost(Value::Null, takes), None);
            assert_eq!(lost(json!({"type": "text"}), takes), None);
            let long = lost(json!({"type": "é".repeat(500)}), takes);
            assert_eq!(long, Some("é".repeat(MAX_TYPE)));
            for odd in [json!({}), json!({"type": 1}), json!("json")] {
                assert_eq!(lost(odd, takes).as_deref(), Some("none"));
            }
        }
    }
}
