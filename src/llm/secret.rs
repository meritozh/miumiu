use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// API-key wrapper that refuses to print itself. Implements `Debug` and
/// `Display` as the literal `[redacted]` so a stray `tracing::debug!("{:?}",
/// config)` cannot leak the value into logs. Callers who genuinely need the
/// underlying string call `expose()`.
///
/// Lightweight in-house alternative to the `secrecy` crate — same intent, no
/// new dependency.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            f.write_str("SecretString(empty)")
        } else {
            f.write_str("SecretString([redacted])")
        }
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            f.write_str("")
        } else {
            f.write_str("[redacted]")
        }
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

// Round-trips as a plain string in JSON — the secrecy is in-process, not
// at-rest. The config file is already user-controlled and lives on disk.
impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(d)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_does_not_leak() {
        let s = SecretString::new("sk-supersecret".into());
        assert_eq!(format!("{s:?}"), "SecretString([redacted])");
        assert_eq!(format!("{s}"), "[redacted]");
    }

    #[test]
    fn empty_is_marked() {
        let s = SecretString::new(String::new());
        assert_eq!(format!("{s:?}"), "SecretString(empty)");
        assert!(s.is_empty());
    }

    #[test]
    fn expose_returns_underlying() {
        let s = SecretString::from("token");
        assert_eq!(s.expose(), "token");
    }

    #[test]
    fn json_roundtrips_as_plain_string() {
        let s = SecretString::from("k");
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v, serde_json::json!("k"));
        let back: SecretString = serde_json::from_value(v).unwrap();
        assert_eq!(back.expose(), "k");
    }
}
