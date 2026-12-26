//! The desktop owns the meaning of the layout value, including future formats.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct LayoutFormat(String);

impl TryFrom<String> for LayoutFormat {
    type Error = &'static str;

    fn try_from(tag: String) -> Result<Self, Self::Error> {
        if (1..=64).contains(&tag.len())
            && tag.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'))
        {
            Ok(Self(tag))
        } else {
            Err("invalid desktop layout format")
        }
    }
}

impl LayoutFormat {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLayout {
    pub format: LayoutFormat,
    pub revision: u64,
    pub value: Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PutDesktopLayout {
    pub format: LayoutFormat,
    /// Zero requires an absent layout.
    pub expected_revision: u64,
    pub value: Value,
}

/// The committed revision on success or the current revision on conflict (zero if absent).
#[derive(Debug, Serialize, Deserialize)]
pub struct DesktopLayoutRevision {
    pub revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_tags_at_construction_and_on_the_wire() {
        for tag in ["", "A", "a_b", "é", "x\n", &"a".repeat(65)] {
            assert!(LayoutFormat::try_from(tag.to_owned()).is_err());
            assert!(serde_json::from_value::<LayoutFormat>(json!(tag)).is_err());
        }
        for tag in ["0", "miumiu.desktop-layout.v1", &"a".repeat(64)] {
            let body = json!({"format": tag, "expectedRevision": 0, "value": null});
            let request: PutDesktopLayout = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(request.format.as_str(), tag);
            assert_eq!(serde_json::to_value(request).unwrap(), body);
        }
    }
}
