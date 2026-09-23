//! Skills feature implementation — extracted to `plugin-feature-skills` (Phase 6c).
//!
//! Re-exported here so existing `crate::skills::*` paths keep working. The
//! nucleus `SkillsFeaturePlugin` wiring and its root service-key glue stay in the
//! root crate until those service keys are relocated (Phase 7).

pub use plugin_feature_skills::*;
