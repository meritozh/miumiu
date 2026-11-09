use miumiu_bundle::{boot, Catalog};
use nucleus_core::{Context, Plugin, ServiceKey};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};

struct HeldResource {
    name: &'static str,
    active: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl Plugin for HeldResource {
    fn name(&self) -> &str {
        self.name
    }
    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let active = self.active.clone();
        active.fetch_add(1, SeqCst);
        ctx.effect_fn(move || async move {
            tokio::task::yield_now().await;
            active.fetch_sub(1, SeqCst);
        });
        Ok(())
    }
}

#[tokio::test]
async fn missing_final_service_releases_all_mounted_resources_before_return() {
    let active = Arc::new(AtomicUsize::new(0));
    let mut catalog = Catalog::new();
    for name in ["miumiu.config", "fixture.worker"] {
        let active = active.clone();
        catalog.add(name, move |_: &()| {
            Arc::new(HeldResource {
                name,
                active: active.clone(),
            })
        });
    }
    let mounts = catalog.mounts();
    let result = boot(
        catalog.source(()),
        mounts,
        |_| Ok(()),
        |app| {
            assert_eq!(active.load(SeqCst), 2);
            Ok(app
                .context()
                .service_key(ServiceKey::<String>::new("fixture/missing"))?)
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!(active.load(SeqCst), 0);
}
