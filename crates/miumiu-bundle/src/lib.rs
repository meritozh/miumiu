//! One ordered inventory supplies both factories and mount specs. The host
//! validates its configuration before the remaining plugins can open storage.
use nucleus_core::{App, Context, MountSpec, Plugin, StaticSource};
use std::sync::Arc;

type Factory<P> = Box<dyn Fn(&P) -> Arc<dyn Plugin> + Send + Sync>;
#[derive(Default)]
pub struct Catalog<P> {
    entries: Vec<(&'static str, Factory<P>)>,
}
impl<P: Send + Sync + 'static> Catalog<P> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
    pub fn add(
        &mut self,
        name: &'static str,
        factory: impl Fn(&P) -> Arc<dyn Plugin> + Send + Sync + 'static,
    ) {
        self.entries.push((name, Box::new(factory)));
    }
    pub fn mounts(&self) -> Vec<MountSpec> {
        self.entries
            .iter()
            .map(|(name, _)| MountSpec::new(*name))
            .collect()
    }
    pub fn source(self, inputs: P) -> StaticSource {
        let inputs = Arc::new(inputs);
        self.entries
            .into_iter()
            .fold(StaticSource::new(), |source, (name, factory)| {
                let inputs = inputs.clone();
                source.register(name, move |_| Ok(factory(&inputs)))
            })
    }
}

/// Every exit after the first mount either hands the live app to the host
/// or waits for teardown, including failures while resolving final services.
pub async fn boot<T>(
    source: StaticSource,
    mounts: Vec<MountSpec>,
    validate: impl FnOnce(&Context) -> anyhow::Result<()>,
    resolve: impl FnOnce(App) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut specs = mounts.into_iter();
    let first = specs
        .next()
        .ok_or_else(|| anyhow::anyhow!("bundle has no config plugin"))?;
    anyhow::ensure!(
        first.name == "miumiu.config",
        "bundle must mount miumiu.config first"
    );
    let app = App::new().with_static(source);
    let startup = async {
        app.mount_batch([first]).await?;
        validate(&app.context())?;
        app.mount_batch(specs).await?;
        resolve(app.clone())
    }
    .await;
    match startup {
        Ok(result) => Ok(result),
        Err(error) => match app.shutdown().await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(anyhow::anyhow!(
                "{error}; startup rollback failed: {cleanup}"
            )),
        },
    }
}
