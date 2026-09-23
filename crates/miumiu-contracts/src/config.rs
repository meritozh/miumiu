//! Config and paths contracts.

use nucleus_core::ServiceKey;

pub static CONFIG: ServiceKey<dyn ConfigService> = ServiceKey::new("miumiu/config");
pub static PATHS: ServiceKey<dyn PathsService> = ServiceKey::new("miumiu/paths");

use async_trait::async_trait;

#[async_trait]
pub trait ConfigService: Send + Sync {
    // Placeholder — AppConfig accessor
}

#[async_trait]
pub trait PathsService: Send + Sync {
    // Placeholder — RuntimePaths accessor
}

/// Source of configuration for plugin construction (replaces StaticSource closure capture).
pub trait ConfigSource: Send + Sync {
    // Placeholder
}
