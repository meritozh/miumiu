use crate::access::AccessStore;
use crate::audit::{
    node_snapshot, AuditAction, AuditContext, AuditFilter, AuditRecord, AuditStore,
};
use crate::builder::NodeBuilder;
use crate::embedder::{DatabaseConfig, Embedder};
use crate::lexical::{searchable_text, LexicalIndex};
use crate::query_impl::{
    collect_query_operator, query_stats_from_catalog, AsyncQueryFuture, AsyncQueryRequest,
    QuerySourceHandle, QueryUdfFn, QUERY_BATCH_SIZE,
};
use crate::runtime::{
    validate_profile, ClientRegistry, DatabaseBuilder, EmbeddingDistance, EmbeddingProfile,
    MemoryProfile, RuntimeStore, SupportedContent,
};
use crate::state::StateStore;
use mmdb_blob::{BlobStore, PutOutcome};
use mmdb_catalog::Catalog;
use mmdb_core::{Content, Edge, Embedding, MemoryNode, NodeKind, Result};
use mmdb_graph::GraphStore;
use mmdb_storage::Storage;
use mmdb_vector::VectorStore;
use parking_lot::Mutex;
use serde_json::json;
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, RwLock};
use ulid::Ulid;

mod index_repair;

/// High-level handle. See the crate-level docs for a quickstart.
pub struct Database {
    pub(crate) storage: Arc<Storage>,
    index_repairs: index_repair::IndexRepairs,
    pub(crate) vector_store: Arc<VectorStore>,
    pub(crate) graph_store: Arc<GraphStore>,
    pub(crate) blob_store: Arc<BlobStore>,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) query_udfs: RwLock<BTreeMap<String, Arc<QueryUdfFn>>>,
    pub(crate) config: DatabaseConfig,
    pub(crate) embedder: Option<Arc<dyn Embedder>>,
    pub(crate) audit_store: Arc<AuditStore>,
    pub(crate) lexical_index: Arc<LexicalIndex>,
    pub(crate) runtime_store: Arc<RuntimeStore>,
    pub(crate) state_store: Arc<StateStore>,
    pub(crate) access_store: Arc<AccessStore>,
    pub(crate) node_mutation_lock: Mutex<()>,
    pub(crate) clients: ClientRegistry,
    pub(crate) profile: RwLock<MemoryProfile>,
}

impl Database {
    /// Open at `path` with [`DatabaseConfig::default`] (tenant=0, model="default").
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::builder(path).build()
    }

    pub fn builder(path: impl AsRef<Path>) -> DatabaseBuilder {
        DatabaseBuilder::new(path)
    }

    /// Open with an explicit config.
    pub fn open_with(path: impl AsRef<Path>, config: DatabaseConfig) -> Result<Self> {
        Self::builder(path).config(config).build()
    }

    pub(crate) fn open_runtime(
        path: impl AsRef<Path>,
        config: DatabaseConfig,
        clients: ClientRegistry,
        requested_profile: Option<MemoryProfile>,
        legacy_embedder: Option<Box<dyn Embedder>>,
    ) -> Result<Self> {
        let path = path.as_ref();
        let storage = Arc::new(Storage::open(path)?);
        let vector_store = Arc::new(VectorStore::open(storage.keyspace.clone())?);
        let graph_store = Arc::new(GraphStore::open(storage.keyspace.clone())?);
        let blob_store = Arc::new(BlobStore::open(path)?);
        let audit_store = Arc::new(AuditStore::open(storage.keyspace.clone())?);
        let lexical_index = Arc::new(LexicalIndex::open(storage.keyspace.clone())?);
        let runtime_store = Arc::new(RuntimeStore::open(storage.keyspace.clone())?);
        let state_store = Arc::new(StateStore::open(storage.keyspace.clone(), config.tenant)?);
        let access_store = Arc::new(AccessStore::open(storage.keyspace.clone())?);
        let catalog = Catalog::default();
        let persisted_profile = runtime_store.load_profile(config.tenant)?;
        let migrate_legacy = requested_profile.is_none() && persisted_profile.is_none();
        let mut profile = requested_profile
            .clone()
            .or(persisted_profile)
            .unwrap_or_default();
        if let Some(embedder) = legacy_embedder.as_ref() {
            if !profile
                .embedding_profiles
                .iter()
                .any(|candidate| candidate.model == embedder.model_name())
            {
                profile.embedding_profiles.push(EmbeddingProfile {
                    id: format!("legacy:{}", embedder.model_name()),
                    client_id: "legacy".into(),
                    model: embedder.model_name().into(),
                    model_revision: "compatibility".into(),
                    dimension: embedder.dim(),
                    distance: EmbeddingDistance::Cosine,
                    supported_content: vec![SupportedContent::Text],
                    supported_mime_types: Vec::new(),
                    weight: 1.0,
                });
            }
        }
        let documents = storage
            .iter_by_time(config.tenant, 0, i64::MAX)
            .map(|node| {
                let node = node?;
                catalog.record_node_insert(config.tenant, node.kind);
                if migrate_legacy {
                    for embedding in &node.embeddings {
                        if !profile
                            .embedding_profiles
                            .iter()
                            .any(|candidate| candidate.model == embedding.model)
                        {
                            profile.embedding_profiles.push(EmbeddingProfile {
                                id: format!("legacy:{}", embedding.model),
                                client_id: "legacy".into(),
                                model: embedding.model.clone(),
                                model_revision: "unknown".into(),
                                dimension: embedding.dim,
                                distance: EmbeddingDistance::Cosine,
                                supported_content: vec![
                                    SupportedContent::Text,
                                    SupportedContent::Json,
                                    SupportedContent::Blob,
                                ],
                                supported_mime_types: Vec::new(),
                                weight: 1.0,
                            });
                        }
                    }
                }
                let projections = runtime_store
                    .projection_statuses(config.tenant, node.id)?
                    .into_iter()
                    .filter_map(|status| {
                        let embedding_profile = profile
                            .embedding_profiles
                            .iter()
                            .find(|candidate| candidate.id == status.profile_id)?;
                        status
                            .is_current_for(embedding_profile, &node)
                            .then_some(status.searchable_text)
                            .flatten()
                    })
                    .collect::<Vec<_>>();
                Ok((node.id, searchable_text(&node, &projections)))
            });
        lexical_index.rebuild(config.tenant, documents)?;
        validate_profile(&profile)?;
        runtime_store.put_profile(config.tenant, &profile)?;
        let db = Self {
            index_repairs: index_repair::IndexRepairs::open(&storage, config.tenant)?,
            storage,
            vector_store,
            graph_store,
            blob_store,
            catalog: Arc::new(catalog),
            query_udfs: RwLock::new(BTreeMap::new()),
            config,
            embedder: legacy_embedder.map(Arc::from),
            audit_store,
            lexical_index,
            runtime_store,
            state_store,
            access_store,
            node_mutation_lock: Mutex::new(()),
            clients,
            profile: RwLock::new(profile),
        };
        db.recover_node_indexes()?;
        if requested_profile.is_some() {
            db.append_audit(
                Ulid::new(),
                AuditAction::Configuration,
                "memory_profile",
                true,
                AuditContext::default(),
                json!({"profile": db.memory_profile()?}),
                None,
            )?;
        }
        db.repair_dream_runs()?;
        db.repair_applying_proposals()?;
        Ok(db)
    }

    /// Open with an explicit config AND a text embedder. Enables auto-embedding
    /// for `Content::Text` nodes that arrive without an embedding for the
    /// configured `default_model`.
    pub fn open_with_embedder(
        path: impl AsRef<Path>,
        config: DatabaseConfig,
        embedder: Box<dyn Embedder>,
    ) -> Result<Self> {
        if embedder.model_name() != config.default_model {
            return Err(mmdb_core::Error::InvalidArgument(format!(
                "embedder model `{}` does not match DatabaseConfig.default_model `{}`",
                embedder.model_name(),
                config.default_model
            )));
        }
        Self::builder(path)
            .config(config)
            .legacy_embedder(embedder)
            .build()
    }

    /// Returns true if an auto-embedder is wired.
    pub fn has_embedder(&self) -> bool {
        self.embedder.is_some()
    }

    /// Borrow the configuration this database was opened with.
    pub fn config(&self) -> &DatabaseConfig {
        &self.config
    }

    pub fn memory_profile(&self) -> Result<MemoryProfile> {
        self.profile
            .read()
            .map(|profile| profile.clone())
            .map_err(|_| mmdb_core::Error::Storage("memory profile lock poisoned".into()))
    }

    pub fn client_registry(&self) -> &ClientRegistry {
        &self.clients
    }

    pub fn state(&self) -> &StateStore {
        &self.state_store
    }

    pub fn audit_records(&self, filter: AuditFilter) -> Result<Vec<AuditRecord>> {
        self.audit_store.list(self.config.tenant, &filter)
    }

    pub fn inspect_operation(&self, operation_id: Ulid) -> Result<Vec<AuditRecord>> {
        self.audit_records(AuditFilter {
            operation_id: Some(operation_id),
            ..AuditFilter::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_audit(
        &self,
        operation_id: Ulid,
        action: AuditAction,
        name: impl Into<String>,
        success: bool,
        context: AuditContext,
        details: serde_json::Value,
        error: Option<String>,
    ) -> Result<()> {
        self.audit_store.append(&AuditRecord {
            id: Ulid::new(),
            operation_id,
            tenant: self.config.tenant,
            at_ms: crate::now_ms(),
            action,
            name: name.into(),
            success,
            context,
            details,
            error,
        })
    }

    /// Register a facade-local query UDF used by [`Self::execute_query`].
    pub fn register_query_udf(
        &self,
        name: impl Into<String>,
        udf: impl Fn(&mmdb_query::Record, &[mmdb_query::Expr]) -> f32 + Send + Sync + 'static,
    ) {
        if let Ok(mut udfs) = self.query_udfs.write() {
            udfs.insert(name.into(), Arc::new(udf));
        }
    }

    /// Insert a node and index every embedding it carries. If an embedder
    /// is configured and the node has no embedding under the embedder's
    /// model, the text body is encoded automatically. Returns the node id.
    pub fn insert(&self, node: MemoryNode) -> Result<Ulid> {
        self.insert_inner(node, false, true)
    }

    pub(crate) fn insert_inner(
        &self,
        node: MemoryNode,
        blob_ref_already_acquired: bool,
        run_legacy_embedder: bool,
    ) -> Result<Ulid> {
        let _guard = self.node_mutation_lock.lock();
        self.insert_inner_unlocked(node, blob_ref_already_acquired, run_legacy_embedder)
    }

    pub(crate) fn insert_inner_unlocked(
        &self,
        node: MemoryNode,
        blob_ref_already_acquired: bool,
        run_legacy_embedder: bool,
    ) -> Result<Ulid> {
        let operation_id = Ulid::new();
        let mut node = node;
        // Force-stamp the configured tenant so users cannot accidentally cross
        // boundaries via NodeBuilder.
        node.tenant = self.config.tenant;

        // Auto-embed: if an embedder is configured AND the node has no
        // embedding under the embedder's model AND its content is text, embed.
        if let Some(embedder) = self.embedder.as_ref().filter(|_| run_legacy_embedder) {
            let model = embedder.model_name();
            let already = node.embeddings.iter().any(|e| e.model == model);
            if !already {
                if let Content::Text(ref t) = node.content {
                    if !t.is_empty() {
                        let embedded = embedder.embed(t);
                        self.append_audit(
                            operation_id,
                            AuditAction::ClientCall,
                            "legacy_embedding",
                            embedded.is_ok(),
                            AuditContext::default(),
                            json!({
                                "request": {"type": "text", "text": t},
                                "model": model,
                                "response": embedded.as_ref().ok().map(|vector| json!({"dimension": vector.len()})),
                            }),
                            embedded.as_ref().err().map(ToString::to_string),
                        )?;
                        let v = embedded?;
                        let dim = v.len() as u32;
                        debug_assert_eq!(
                            dim,
                            embedder.dim(),
                            "embedder produced vector of unexpected dim"
                        );
                        node.embeddings.push(Embedding {
                            model: model.to_string(),
                            dim,
                            vector: SmallVec::from_vec(v),
                        });
                    }
                }
            }
        }

        let id = node.id;
        self.recover_node_indexes()?;
        let previous = self.storage.get_node(self.config.tenant, id)?;
        if previous.is_some() {
            node.updated_at_ms = crate::now_ms();
        }
        node.revision = previous.as_ref().map_or(node.revision.max(1), |old| {
            old.revision.max(node.revision).saturating_add(1).max(1)
        });
        if node.valid_from_ms.is_none() {
            node.valid_from_ms = Some(node.created_at_ms);
        }
        self.validate_node_embeddings(&node)?;

        let previous_blob_hash = previous.as_ref().and_then(|node| blob_hash(&node.content));
        let next_blob_hash = blob_hash(&node.content);
        self.index_repairs
            .begin(id, previous.as_ref(), Some(&node))?;
        let acquired_next_blob =
            if !blob_ref_already_acquired && next_blob_hash != previous_blob_hash {
                if let Some(hash) = next_blob_hash {
                    self.blob_store.inc_ref(&hash)?;
                    true
                } else {
                    false
                }
            } else {
                false
            };

        if let Err(err) = self.storage.put_node(&node) {
            // SyncAll may fail after the base batch became visible. Keep its
            // blob reservation unless we know the new reference was not installed.
            if acquired_next_blob
                && matches!(self.get(id), Ok(ref found) if found.as_ref().and_then(|n|blob_hash(&n.content)) != next_blob_hash)
            {
                if let Some(hash) = next_blob_hash {
                    let _ = self.blob_store.dec_ref(&hash);
                }
            }
            let _ = self.append_audit(
                operation_id,
                AuditAction::Failure,
                "put_node",
                false,
                AuditContext::default(),
                json!({"after": node_snapshot(&node)}),
                Some(err.to_string()),
            );
            return Err(err);
        }
        let previous_snapshot = previous.as_ref().map(node_snapshot);
        if let Some(previous) = previous {
            for emb in &previous.embeddings {
                self.vector_store
                    .delete(self.config.tenant, &emb.model, id)?;
            }
            self.release_previous_blob_if_replaced(&previous.content, &node.content)?;
            if previous.kind != node.kind {
                self.catalog
                    .record_node_delete(self.config.tenant, previous.kind);
                self.catalog
                    .record_node_insert(self.config.tenant, node.kind);
            }
        } else {
            self.catalog
                .record_node_insert(self.config.tenant, node.kind);
        }
        for emb in &node.embeddings {
            self.vector_store
                .insert(self.config.tenant, &emb.model, id, &emb.vector)?;
        }
        let projections = self.current_projection_texts(&node)?;
        self.lexical_index.upsert(
            self.config.tenant,
            id,
            &searchable_text(&node, &projections),
        )?;
        self.append_audit(
            operation_id,
            AuditAction::Mutation,
            if previous_snapshot.is_some() {
                "update_node"
            } else {
                "insert_node"
            },
            true,
            AuditContext::default(),
            json!({"before": previous_snapshot, "after": node_snapshot(&node)}),
            None,
        )?;
        self.index_repairs.finish()?;
        Ok(id)
    }

    fn validate_node_embeddings(&self, node: &MemoryNode) -> Result<()> {
        let mut seen_models = BTreeMap::new();
        for emb in &node.embeddings {
            if emb.dim as usize != emb.vector.len() {
                return Err(mmdb_core::Error::InvalidArgument(format!(
                    "embedding `{}` declares dim {}, got {} values",
                    emb.model,
                    emb.dim,
                    emb.vector.len()
                )));
            }
            if seen_models.insert(emb.model.clone(), emb.dim).is_some() {
                return Err(mmdb_core::Error::InvalidArgument(format!(
                    "duplicate embedding model `{}` on node {}",
                    emb.model, node.id
                )));
            }
            self.vector_store.validate_insert(
                self.config.tenant,
                &emb.model,
                emb.vector.as_slice(),
            )?;
        }
        Ok(())
    }

    pub(crate) fn reconcile_node_indexes_unlocked(&self, node: &MemoryNode) -> Result<()> {
        self.validate_node_embeddings(node)?;
        for embedding in &node.embeddings {
            self.vector_store
                .delete(self.config.tenant, &embedding.model, node.id)?;
            self.vector_store.insert(
                self.config.tenant,
                &embedding.model,
                node.id,
                embedding.vector.as_slice(),
            )?;
        }
        self.reindex_node_unlocked(node)
    }

    /// Convenience: insert raw text. Requires an embedder to be configured.
    pub fn insert_text(&self, kind: NodeKind, text: impl Into<String>) -> Result<Ulid> {
        if self.embedder.is_none() {
            return Err(mmdb_core::Error::InvalidArgument(
                "insert_text requires an embedder (use Database::open_with_embedder)".into(),
            ));
        }
        let node = NodeBuilder::new(kind).text(text).build();
        self.insert(node)
    }

    /// Async variant of [`Self::insert_text`] for remote embedding providers.
    pub async fn insert_text_async(&self, kind: NodeKind, text: impl Into<String>) -> Result<Ulid> {
        let embedder = self.embedder.as_ref().ok_or_else(|| {
            mmdb_core::Error::InvalidArgument(
                "insert_text_async requires an embedder (use Database::open_with_embedder)".into(),
            )
        })?;
        let text = text.into();
        let operation_id = Ulid::new();
        let embedded = embedder.embed_async(&text).await;
        self.append_audit(
            operation_id,
            AuditAction::ClientCall,
            "legacy_embedding",
            embedded.is_ok(),
            AuditContext::default(),
            json!({
                "request": {"type": "text", "text": text},
                "model": embedder.model_name(),
                "response": embedded.as_ref().ok().map(|vector| json!({"dimension": vector.len()})),
            }),
            embedded.as_ref().err().map(ToString::to_string),
        )?;
        let vector = embedded?;
        debug_assert_eq!(
            vector.len() as u32,
            embedder.dim(),
            "embedder produced vector of unexpected dim"
        );
        let node = NodeBuilder::new(kind)
            .text(text)
            .embedding(embedder.model_name(), vector)
            .build();
        self.insert(node)
    }

    /// Fetch a node by id. Returns `Ok(None)` if it does not exist.
    pub fn get(&self, id: Ulid) -> Result<Option<MemoryNode>> {
        self.storage.get_node(self.config.tenant, id)
    }

    /// Time-window scan over `created_at_ms` in `[from_ms, to_ms]`, capped at `limit`.
    pub fn scan_by_time(&self, from_ms: i64, to_ms: i64, limit: usize) -> Result<Vec<MemoryNode>> {
        self.storage
            .scan_by_time(self.config.tenant, from_ms, to_ms, limit)
    }

    /// Return nodes whose metadata contains exactly `key = value`.
    ///
    /// Results are ordered by creation time and then node id, independent of the
    /// metadata index's internal iteration order. Lifecycle state is not filtered.
    pub fn nodes_by_metadata(
        &self,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<Vec<MemoryNode>> {
        let mut nodes = self
            .storage
            .nodes_by_metadata(self.config.tenant, key, value)?;
        nodes.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(nodes)
    }

    /// Soft-retract a memory from current recall while preserving historical state.
    ///
    /// Calling this without an expected revision is idempotent. When a revision is
    /// supplied it must match the current node, including for an already-retracted
    /// node, so stale callers receive an explicit conflict instead of silent success.
    pub fn retract(
        &self,
        id: Ulid,
        expected_revision: Option<u64>,
        reason: impl Into<String>,
        context: AuditContext,
    ) -> Result<MemoryNode> {
        let operation_id = Ulid::new();
        let reason = reason.into();
        let (before, already_retracted, result) = {
            let _guard = self.node_mutation_lock.lock();
            let before = self.get(id)?;
            let already_retracted = before
                .as_ref()
                .is_some_and(|node| node.state == mmdb_core::MemoryState::Retracted);
            let result = (|| {
                let mut node = before.clone().ok_or(mmdb_core::Error::NotFound)?;
                if let Some(expected) = expected_revision {
                    if node.revision != expected {
                        return Err(mmdb_core::Error::InvalidArgument(format!(
                            "stale node revision for {id}: expected {expected}, found {}",
                            node.revision
                        )));
                    }
                }
                if node.state == mmdb_core::MemoryState::Retracted && node.valid_to_ms.is_some() {
                    return Ok(node);
                }

                let retracted_at = crate::now_ms();
                let was_pending = node.state == mmdb_core::MemoryState::Pending;
                node.state = mmdb_core::MemoryState::Retracted;
                if was_pending {
                    node.valid_from_ms = Some(retracted_at);
                    node.valid_to_ms = Some(retracted_at);
                } else {
                    node.valid_to_ms = Some(
                        node.valid_to_ms
                            .map_or(retracted_at, |current| current.min(retracted_at)),
                    );
                }
                self.insert_inner_unlocked(node, false, false)?;
                self.get(id)?.ok_or(mmdb_core::Error::NotFound)
            })();
            (before, already_retracted, result)
        };
        self.append_audit(
            operation_id,
            AuditAction::Mutation,
            "retract_node",
            result.is_ok(),
            context,
            json!({
                "id": id,
                "expected_revision": expected_revision,
                "reason": reason,
                "outcome": result.as_ref().ok().map(|_| if already_retracted { "already_retracted" } else { "retracted" }),
                "before": before.as_ref().map(node_snapshot),
                "after": result.as_ref().ok().map(node_snapshot),
            }),
            result.as_ref().err().map(ToString::to_string),
        )?;
        result
    }

    /// Hard-delete a node and all of its embeddings from every index.
    pub fn delete(&self, id: Ulid) -> Result<()> {
        let _guard = self.node_mutation_lock.lock();
        self.recover_node_indexes()?;
        let operation_id = Ulid::new();
        if let Some(node) = self.storage.get_node(self.config.tenant, id)? {
            self.index_repairs.begin(id, Some(&node), None)?;
            // Commit removal of the owning record before releasing its reference.
            self.storage.delete_node(self.config.tenant, id)?;
            for emb in &node.embeddings {
                self.vector_store
                    .delete(self.config.tenant, &emb.model, id)?;
            }
            self.release_blob_ref(&node.content)?;
            self.lexical_index.delete(self.config.tenant, id)?;
            self.access_store.delete(self.config.tenant, id)?;
            self.catalog
                .record_node_delete(self.config.tenant, node.kind);
            self.append_audit(
                operation_id,
                AuditAction::Mutation,
                "delete_node",
                true,
                AuditContext::default(),
                json!({"before": node_snapshot(&node)}),
                None,
            )?;
            self.index_repairs.finish()?;
            Ok(())
        } else {
            self.storage.delete_node(self.config.tenant, id)?;
            self.access_store.delete(self.config.tenant, id)?;
            self.append_audit(
                operation_id,
                AuditAction::Mutation,
                "delete_node",
                true,
                AuditContext::default(),
                json!({"id": id, "existed": false}),
                None,
            )
        }
    }

    /// Store bytes in the content-addressed blob store and insert a blob-backed node.
    ///
    /// For payloads ≤ [`mmdb_blob::INLINE_THRESHOLD`] (64 KB) the bytes are
    /// additionally embedded inside the node record so a subsequent
    /// [`Self::get`] returns the payload directly without a blob-fs read.
    /// The blob store still tracks refcounts uniformly.
    pub fn insert_blob(
        &self,
        kind: NodeKind,
        reader: impl Read,
        mime: impl Into<String>,
    ) -> Result<Ulid> {
        let mime = mime.into();
        let outcome = self.blob_store.put_stream(reader)?;
        let node = match outcome {
            PutOutcome::InlinedSmall { r#ref, bytes } => NodeBuilder::new(kind)
                .blob_inlined(r#ref.hash, bytes, mime)
                .build(),
            PutOutcome::OnDisk(r#ref) => NodeBuilder::new(kind)
                .blob(r#ref.hash, r#ref.size, mime)
                .build(),
        };
        let hash = blob_hash(&node.content).expect("blob content always has a hash");
        let id = node.id;
        let _guard = self.node_mutation_lock.lock();
        match self.insert_inner_unlocked(node, true, true) {
            Ok(id) => Ok(id),
            Err(err) => {
                // A failure after the node commit must not release its live content.
                if matches!(self.get(id), Ok(None)) {
                    let _ = self.blob_store.dec_ref(&hash);
                }
                Err(err)
            }
        }
    }

    /// Read blob bytes by content hash.
    ///
    /// If `preferred_id` is given and its node carries inlined bytes for
    /// `hash`, returns them directly (no blob-fs round-trip). Otherwise
    /// falls back to the blob store.
    pub fn get_blob_stream(&self, hash: &[u8; 32]) -> Result<Box<dyn Read + Send>> {
        self.blob_store.get_stream(hash)
    }

    /// Read blob bytes by content hash, trying to short-circuit to inlined
    /// bytes if the specific node `id` already has them embedded.
    pub fn get_blob_stream_for(&self, hash: &[u8; 32], id: Ulid) -> Result<Box<dyn Read + Send>> {
        if let Some(node) = self.storage.get_node(self.config.tenant, id)? {
            if let Content::Blob {
                hash: node_hash,
                inline: Some(bytes),
                ..
            } = &node.content
            {
                if node_hash == hash {
                    return Ok(Box::new(std::io::Cursor::new(bytes.clone())));
                }
            }
        }
        self.blob_store.get_stream(hash)
    }

    /// Return the persisted blob refcount, if present.
    pub fn blob_refcount(&self, hash: &[u8; 32]) -> Result<Option<u64>> {
        self.blob_store.refcount(hash)
    }

    /// Physically remove blobs whose refcount reached zero.
    pub fn gc_blobs(&self) -> Result<usize> {
        let result = self.blob_store.gc();
        self.append_audit(
            Ulid::new(),
            AuditAction::Mutation,
            "gc_blobs",
            result.is_ok(),
            AuditContext::default(),
            json!({"removed": result.as_ref().ok()}),
            result.as_ref().err().map(ToString::to_string),
        )?;
        result
    }

    fn release_previous_blob_if_replaced(&self, previous: &Content, next: &Content) -> Result<()> {
        let previous_hash = blob_hash(previous);
        if previous_hash.is_some() && previous_hash != blob_hash(next) {
            self.release_blob_ref(previous)?;
        }
        Ok(())
    }

    fn release_blob_ref(&self, content: &Content) -> Result<()> {
        if let Content::Blob { hash, .. } = content {
            match self.blob_store.dec_ref(hash) {
                Ok(()) | Err(mmdb_core::Error::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Graph API
    // -----------------------------------------------------------------------

    /// Add an edge between two nodes. The edge is duplicated into a reverse
    /// index so [`Self::neighbours_in`] is also O(neighbours).
    pub fn add_edge(&self, edge: Edge) -> Result<()> {
        let _guard = self.node_mutation_lock.lock();
        self.add_edge_unlocked(edge)
    }

    pub(crate) fn add_edge_unlocked(&self, edge: Edge) -> Result<()> {
        if edge.label == "derived_from" && edge.src == edge.dst {
            return Err(mmdb_core::Error::InvalidArgument(
                "derived_from relation cannot reference itself".into(),
            ));
        }
        if !edge.weight.is_finite() || !(0.0..=1.0).contains(&edge.weight) {
            return Err(mmdb_core::Error::InvalidArgument(
                "edge weight must be finite and between 0 and 1".into(),
            ));
        }
        for evidence in &edge.evidence {
            if self
                .storage
                .get_node(self.config.tenant, *evidence)?
                .is_none()
            {
                return Err(mmdb_core::Error::InvalidArgument(format!(
                    "edge evidence node {evidence} does not exist"
                )));
            }
        }
        let operation_id = Ulid::new();
        let mut edge = edge;
        let previous = self
            .graph_store
            .neighbours_out(self.config.tenant, edge.src, Some(&edge.label))?
            .into_iter()
            .find(|candidate| candidate.dst == edge.dst);
        edge.revision = previous.as_ref().map_or(edge.revision.max(1), |old| {
            old.revision.max(edge.revision).saturating_add(1).max(1)
        });
        if edge.valid_from_ms.is_none() {
            edge.valid_from_ms = Some(edge.created_at_ms);
        }
        self.graph_store
            .add_edge(self.config.tenant, edge.clone())?;
        self.append_audit(
            operation_id,
            AuditAction::Mutation,
            "add_edge",
            true,
            AuditContext::default(),
            json!({"before": previous, "after": edge}),
            None,
        )
    }

    /// Remove an edge identified by `(src, dst, label)`.
    pub fn remove_edge(&self, src: Ulid, dst: Ulid, label: &str) -> Result<()> {
        let _guard = self.node_mutation_lock.lock();
        self.remove_edge_unlocked(src, dst, label)
    }

    pub(crate) fn remove_edge_unlocked(&self, src: Ulid, dst: Ulid, label: &str) -> Result<()> {
        let previous = self
            .graph_store
            .neighbours_out(self.config.tenant, src, Some(label))?
            .into_iter()
            .find(|edge| edge.dst == dst);
        self.graph_store
            .remove_edge(self.config.tenant, src, dst, label)?;
        self.append_audit(
            Ulid::new(),
            AuditAction::Mutation,
            "remove_edge",
            true,
            AuditContext::default(),
            json!({"before": previous, "src": src, "dst": dst, "label": label}),
            None,
        )
    }

    /// List outgoing edges, optionally filtered by label.
    pub fn neighbours_out(&self, node: Ulid, label: Option<&str>) -> Result<Vec<Edge>> {
        self.graph_store
            .neighbours_out(self.config.tenant, node, label)
    }

    /// List incoming edges, optionally filtered by label.
    pub fn neighbours_in(&self, node: Ulid, label: Option<&str>) -> Result<Vec<Edge>> {
        self.graph_store
            .neighbours_in(self.config.tenant, node, label)
    }

    /// Enumerate graph edge labels observed for this database tenant.
    pub fn edge_labels(&self) -> Result<Vec<String>> {
        self.graph_store.labels(self.config.tenant)
    }

    // -----------------------------------------------------------------------
    // Query execution
    // -----------------------------------------------------------------------

    /// Execute a [`mmdb_query::LogicalPlan`] against this database's real
    /// storage/vector/graph stores and return lightweight query records.
    ///
    /// This is intentionally a facade-level bridge: `mmdb-query` stays free of
    /// storage dependencies, while the user-facing `mmdb` crate can bind IR
    /// leaves to persisted sources.
    pub fn execute_query(&self, plan: &mmdb_query::LogicalPlan) -> Result<Vec<mmdb_query::Record>> {
        self.execute_query_physical(plan)
    }

    /// Execute a [`mmdb_query::LogicalPlan`] through the source-backed physical
    /// executor, including facade-local UDFs registered with
    /// [`Self::register_query_udf`].
    pub fn execute_query_physical(
        &self,
        plan: &mmdb_query::LogicalPlan,
    ) -> Result<Vec<mmdb_query::Record>> {
        let operation_id = Ulid::new();
        let result = (|| {
            let executor = self.source_executor_with_udfs()?;
            let mut op = executor.compile(plan, QUERY_BATCH_SIZE)?;
            collect_query_operator(&mut *op)
        })();
        self.append_audit(
            operation_id,
            AuditAction::Query,
            "execute_query",
            result.is_ok(),
            AuditContext::default(),
            json!({
                "plan": audit_plan(plan),
                "result_count": result.as_ref().map(Vec::len).ok(),
                "results": result.as_ref().ok().map(|rows| rows.iter().map(|row| json!({
                    "node_id": row.node_id,
                    "score": row.score,
                })).collect::<Vec<_>>()),
            }),
            result.as_ref().err().map(ToString::to_string),
        )?;
        result
    }

    fn source_executor_with_udfs(&self) -> Result<mmdb_query::SourceExecutor<'_, Self>> {
        let udfs = self.query_udfs_snapshot()?;
        let mut executor = mmdb_query::SourceExecutor::new(self);
        for (name, udf) in udfs.iter() {
            executor = executor.with_udf(name.clone(), udf.clone());
        }
        Ok(executor)
    }

    fn query_udfs_snapshot(&self) -> Result<BTreeMap<String, Arc<QueryUdfFn>>> {
        self.query_udfs
            .read()
            .map(|udfs| {
                udfs.iter()
                    .map(|(name, udf)| (name.clone(), udf.clone()))
                    .collect()
            })
            .map_err(|_| mmdb_core::Error::Storage("query UDF registry read lock poisoned".into()))
    }

    /// Return optimizer stats derived from the facade catalog for the current
    /// tenant. Reopen rebuilds this catalog from persisted nodes, so callers can
    /// feed stats into `mmdb-query` planning without rescanning at plan time.
    pub fn query_optimizer_stats(&self) -> mmdb_query::Stats {
        query_stats_from_catalog(self.catalog.tenant_stats(self.config.tenant))
    }

    /// Async counterpart to [`Self::execute_query`].
    ///
    /// The storage/vector/graph crates expose synchronous APIs, so this future
    /// offloads source-backed physical execution to a worker thread. Polling the
    /// future starts the worker and returns `Pending`; the worker wakes the
    /// caller when the real store execution path finishes.
    pub fn execute_query_async(
        &self,
        plan: &mmdb_query::LogicalPlan,
    ) -> impl Future<Output = Result<Vec<mmdb_query::Record>>> + Send + 'static {
        let future = AsyncQueryFuture::new(AsyncQueryRequest {
            source: QuerySourceHandle {
                storage: self.storage.clone(),
                vector_store: self.vector_store.clone(),
                graph_store: self.graph_store.clone(),
                embedder: self.embedder.clone(),
                config: self.config.clone(),
                audit_store: self.audit_store.clone(),
            },
            udfs: self.query_udfs_snapshot(),
            plan: plan.clone(),
        });
        let audit_store = self.audit_store.clone();
        let tenant = self.config.tenant;
        let operation_id = Ulid::new();
        let plan = audit_plan(plan);
        async move {
            let result = future.await;
            audit_store.append(&AuditRecord {
                id: Ulid::new(),
                operation_id,
                tenant,
                at_ms: crate::now_ms(),
                action: AuditAction::Query,
                name: "execute_query_async".into(),
                success: result.is_ok(),
                context: AuditContext::default(),
                details: json!({
                    "plan": plan,
                    "result_count": result.as_ref().map(Vec::len).ok(),
                    "results": result.as_ref().ok().map(|rows| rows.iter().map(|row| json!({
                        "node_id": row.node_id,
                        "score": row.score,
                    })).collect::<Vec<_>>()),
                }),
                error: result.as_ref().err().map(ToString::to_string),
            })?;
            result
        }
    }

    pub(crate) fn graph_expand_query_rows(
        &self,
        seeds: Vec<mmdb_query::Record>,
        relation: Option<&str>,
        depth: u8,
    ) -> Result<Vec<mmdb_query::Record>> {
        crate::query_impl::graph_expand_query_rows_from(
            &self.storage,
            &self.graph_store,
            self.config.tenant,
            seeds,
            relation,
            depth,
        )
    }
}

fn blob_hash(content: &Content) -> Option<[u8; 32]> {
    match content {
        Content::Blob { hash, .. } => Some(*hash),
        _ => None,
    }
}

fn audit_plan(plan: &mmdb_query::LogicalPlan) -> serde_json::Value {
    use mmdb_query::{LogicalPlan, VectorRef};

    match plan {
        LogicalPlan::Scan { table, filter } => json!({
            "operator": "scan",
            "table": format!("{table:?}"),
            "filter": filter.as_ref().map(|value| format!("{value:#?}")),
        }),
        LogicalPlan::VectorSearch {
            query,
            k,
            filter,
            model,
        } => json!({
            "operator": "vector_search",
            "query": match query {
                VectorRef::Text(text) => json!({"type": "text", "text": text}),
                VectorRef::Vector(vector) => json!({"type": "vector", "dimension": vector.len()}),
            },
            "k": k,
            "filter": filter.as_ref().map(|value| format!("{value:#?}")),
            "model": model.0,
        }),
        LogicalPlan::GraphExpand {
            from,
            relation,
            depth,
        } => json!({
            "operator": "graph_expand",
            "from": audit_plan(from),
            "relation": relation,
            "depth": depth,
        }),
        LogicalPlan::Filter { input, pred } => json!({
            "operator": "filter",
            "input": audit_plan(input),
            "predicate": format!("{pred:#?}"),
        }),
        LogicalPlan::Score { input, expr } => json!({
            "operator": "score",
            "input": audit_plan(input),
            "expression": format!("{expr:#?}"),
        }),
        LogicalPlan::TopK { input, k, by } => json!({
            "operator": "top_k",
            "input": audit_plan(input),
            "k": k,
            "by": format!("{by:?}"),
        }),
        LogicalPlan::Join { left, right, on } => json!({
            "operator": "join",
            "left": audit_plan(left),
            "right": audit_plan(right),
            "on": format!("{on:?}"),
        }),
        LogicalPlan::Aggregate {
            input,
            group_by,
            aggregate,
        } => json!({
            "operator": "aggregate",
            "input": audit_plan(input),
            "group_by": format!("{group_by:?}"),
            "aggregate": format!("{aggregate:?}"),
        }),
        LogicalPlan::Project { input, fields } => json!({
            "operator": "project",
            "input": audit_plan(input),
            "fields": format!("{fields:?}"),
        }),
        LogicalPlan::Udf { input, name, args } => json!({
            "operator": "udf",
            "input": audit_plan(input),
            "name": name,
            "arguments": format!("{args:?}"),
        }),
    }
}
