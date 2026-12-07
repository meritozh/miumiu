use mmdb::{StateStore, StoreFormatDescriptor};
use std::path::Path;

const RUNTIME_STORE_FORMAT_ID: &str = "miumiu-runtime-v2";

pub fn runtime_store_format() -> StoreFormatDescriptor {
    StoreFormatDescriptor::new(RUNTIME_STORE_FORMAT_ID)
        .expect("the MiuMiu runtime store format identifier is static and valid")
}

pub fn open(path: impl AsRef<Path>) -> anyhow::Result<StateStore> {
    Ok(StateStore::open_path(path, 0, &runtime_store_format())?)
}
