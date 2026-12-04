//! Redacted secret wrapper.
//!
//! [`SecretString`] never reveals its contents through `Debug`, `Display` or
//! `Serialize`. The plaintext is only reachable through [`SecretString::expose`],
//! which makes every read site explicit and greppable. Memory is zeroized on drop.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use zeroize::Zeroize;

/// Marker emitted in place of any secret value.
pub const REDACTED: &str = "[REDACTED]";

/// A secret string that is redacted everywhere except [`SecretString::expose`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the plaintext. Call sites must never log or serialize the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A short, non-reversible hint (last 4 chars) suitable for UI display.
    pub fn hint(&self) -> String {
        let chars: Vec<char> = self.0.chars().collect();
        if chars.len() <= 8 {
            return "••••".to_string();
        }
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

/// Secrets may be *accepted* from config files and write APIs, never emitted.
impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_display_and_json_are_redacted() {
        let s = SecretString::new("sk-live-very-secret-value");
        assert_eq!(format!("{s:?}"), REDACTED);
        assert_eq!(format!("{s}"), REDACTED);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, format!("\"{REDACTED}\""));
        assert!(!json.contains("very-secret"));
        assert_eq!(s.expose(), "sk-live-very-secret-value");
        assert_eq!(s.hint(), "••••alue");
    }

    #[test]
    fn nested_struct_debug_is_redacted() {
        #[derive(Debug, Serialize)]
        struct Holder {
            name: &'static str,
            token: SecretString,
        }
        let h = Holder {
            name: "x",
            token: "tok-123456789".into(),
        };
        assert!(!format!("{h:?}").contains("tok-123456789"));
        assert!(!serde_json::to_string(&h).unwrap().contains("tok-123456789"));
    }
}
