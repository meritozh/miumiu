use mmdb::{StateStore, StoreFormatDescriptor};
use nucleus_core::{Context, Error, Plugin, ServiceKey};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

const RUNTIME_STORE_FORMAT_ID: &str = "miumiu-runtime-v2";

pub fn runtime_store_format() -> StoreFormatDescriptor {
    StoreFormatDescriptor::new(RUNTIME_STORE_FORMAT_ID)
        .expect("the MiuMiu runtime store format identifier is static and valid")
}

pub fn open(path: impl AsRef<Path>) -> anyhow::Result<StateStore> {
    Ok(StateStore::open_path(path, 0, &runtime_store_format())?)
}
pub const STATE: ServiceKey<StateStore> = ServiceKey::new("miumiu/state-database");
pub struct DatabasePlugin {
    validate: fn(&StateStore) -> anyhow::Result<()>,
}
impl DatabasePlugin {
    /// Product-owned formats must be checked before any recovery consumer is published.
    pub fn new(validate: fn(&StateStore) -> anyhow::Result<()>) -> Self {
        Self { validate }
    }
}
#[async_trait::async_trait]
impl Plugin for DatabasePlugin {
    fn name(&self) -> &str {
        "miumiu.state-database"
    }
    fn inject(&self) -> &[String] {
        static DEPS: OnceLock<Vec<String>> = OnceLock::new();
        DEPS.get_or_init(|| vec![miumiu_contracts::paths::INSTALLATION_PATHS.name().into()])
    }
    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let paths = ctx.service_key(miumiu_contracts::paths::INSTALLATION_PATHS)?;
        let err = |e: anyhow::Error| Error::ApplyFailed(self.name().into(), e.to_string());
        let state = open(&paths.runtime_store_dir).map_err(err)?;
        (self.validate)(&state).map_err(err)?;
        ctx.provide_key(STATE, Arc::new(state)).await
    }
}
