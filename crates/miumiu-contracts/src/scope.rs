//! The host maps Nucleus mount groups and agent feature scopes into one namespace.
use miumiu_core::FeatureScopeId;
use nucleus_core::{ScopeId, ServiceKey};

pub trait FeatureScopes: Send + Sync {
    /// Repeated lookups for one mount group return the same scope.
    /// The global mount group maps to the global feature scope.
    fn for_component(&self, component: ScopeId) -> FeatureScopeId;
}

pub const FEATURE_SCOPES: ServiceKey<dyn FeatureScopes> = ServiceKey::new("miumiu/feature-scopes");
