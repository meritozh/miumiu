// Moved to miumiu-contracts (Phase 2). Re-exported here so existing
// `crate::llm::secret::SecretString` paths keep working.
pub use miumiu_contracts::llm::SecretString;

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
    fn expose_returns_underlying_string() {
        let s = SecretString::new("k".into());
        assert_eq!(s.expose(), "k");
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
