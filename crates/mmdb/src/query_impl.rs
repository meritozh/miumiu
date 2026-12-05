use crate::audit::{AuditAction, AuditContext, AuditRecord, AuditStore};
use crate::convert::{node_to_query_record, query_predicate_matches, resolve_query_vector};
use crate::embedder::Embedder;
use crate::Database;
use mmdb_core::Result;
use mmdb_graph::{Direction, GraphStore};
use mmdb_storage::Storage;
use mmdb_vector::VectorStore;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use ulid::Ulid;

pub(crate) const QUERY_BATCH_SIZE: usize = 1024;

pub(crate) type QueryUdfFn = mmdb_query::UdfFn;

#[derive(Clone)]
pub(crate) struct QuerySourceHandle {
    pub(crate) storage: Arc<Storage>,
    pub(crate) vector_store: Arc<VectorStore>,
    pub(crate) graph_store: Arc<GraphStore>,
    pub(crate) embedder: Option<Arc<dyn Embedder>>,
    pub(crate) config: crate::embedder::DatabaseConfig,
    pub(crate) audit_store: Arc<AuditStore>,
}

pub(crate) struct AsyncQueryRequest {
    pub(crate) source: QuerySourceHandle,
    pub(crate) udfs: Result<BTreeMap<String, Arc<QueryUdfFn>>>,
    pub(crate) plan: mmdb_query::LogicalPlan,
}

pub(crate) struct AsyncQueryFuture {
    request: Option<AsyncQueryRequest>,
    state: Arc<Mutex<AsyncQueryState>>,
}

pub(crate) struct AsyncQueryState {
    pub(crate) result: Option<Result<Vec<mmdb_query::Record>>>,
    pub(crate) waker: Option<Waker>,
}

impl AsyncQueryFuture {
    pub(crate) fn new(request: AsyncQueryRequest) -> Self {
        Self {
            request: Some(request),
            state: Arc::new(Mutex::new(AsyncQueryState {
                result: None,
                waker: None,
            })),
        }
    }
}

impl Future for AsyncQueryFuture {
    type Output = Result<Vec<mmdb_query::Record>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        {
            let mut state = self.state.lock().expect("async query state mutex poisoned");
            if let Some(result) = state.result.take() {
                return Poll::Ready(result);
            }
            state.waker = Some(cx.waker().clone());
        }

        if let Some(request) = self.request.take() {
            let state = self.state.clone();
            std::thread::spawn(move || {
                let result = execute_async_query_request(request);
                let waker = {
                    let mut state = state.lock().expect("async query state mutex poisoned");
                    state.result = Some(result);
                    state.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
        }

        Poll::Pending
    }
}

fn execute_async_query_request(request: AsyncQueryRequest) -> Result<Vec<mmdb_query::Record>> {
    let udfs = request.udfs?;
    let mut executor = mmdb_query::SourceExecutor::new(&request.source);
    for (name, udf) in udfs {
        executor = executor.with_udf(name, udf);
    }
    let mut op = executor.compile(&request.plan, QUERY_BATCH_SIZE)?;
    collect_query_operator(&mut *op)
}

// Intersect conjunctive timestamp predicates with the storage index's half-open range.
fn time_bounds(predicate: &mmdb_query::Predicate, lo: &mut i64, hi: &mut i64) {
    use mmdb_query::{FieldRef::CreatedAtMs, Literal::I64, Predicate::*};
    match predicate {
        And(children) => {
            for child in children {
                time_bounds(child, lo, hi);
            }
        }
        Gt(CreatedAtMs, I64(t)) => *lo = (*lo).max(t.saturating_add(1)),
        Gte(CreatedAtMs, I64(t)) => *lo = (*lo).max(*t),
        Lt(CreatedAtMs, I64(t)) => *hi = (*hi).min(*t),
        Lte(CreatedAtMs, I64(t)) => *hi = (*hi).min(t.saturating_add(1)),
        Eq(CreatedAtMs, I64(t)) => {
            *lo = (*lo).max(*t);
            *hi = (*hi).min(t.saturating_add(1));
        }
        _ => {}
    }
}

fn scan_rows(
    storage: &Storage,
    tenant: u32,
    table: &mmdb_query::TableId,
    filter: Option<&mmdb_query::Predicate>,
    descending: bool,
) -> Result<Box<dyn Iterator<Item = Result<mmdb_query::Record>>>> {
    if table != &mmdb_query::TableId::Nodes {
        return Err(mmdb_core::Error::InvalidArgument(format!(
            "database query source does not support scanning {table:?}"
        )));
    }
    let (mut lo, mut hi) = (0, i64::MAX);
    if let Some(predicate) = filter {
        time_bounds(predicate, &mut lo, &mut hi);
    }
    if lo >= hi {
        return Ok(Box::new(std::iter::empty()));
    }
    let filter = filter.cloned();
    Ok(Box::new(
        storage
            .iter_by_time_ordered(tenant, lo, hi, descending)
            .filter_map(move |node| {
                let row = node.map(node_to_query_record);
                match &row {
                    Ok(record)
                        if filter
                            .as_ref()
                            .is_some_and(|p| !query_predicate_matches(record, p)) =>
                    {
                        None
                    }
                    _ => Some(row),
                }
            }),
    ))
}

fn ordered_scan_rows(
    storage: &Storage,
    tenant: u32,
    table: &mmdb_query::TableId,
    filter: Option<&mmdb_query::Predicate>,
    order: &mmdb_query::SortKey,
) -> Result<Option<mmdb_query::RowStream<'static>>> {
    let descending = match order {
        mmdb_query::SortKey::CreatedAtDesc => true,
        mmdb_query::SortKey::Field(mmdb_query::FieldRef::CreatedAtMs) => false,
        _ => return Ok(None),
    };
    Ok(Some(scan_rows(storage, tenant, table, filter, descending)?))
}

impl mmdb_query::QuerySource for QuerySourceHandle {
    fn range_scan(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Vec<mmdb_query::Record>> {
        self.scan_rows(table, filter)?.collect()
    }

    fn scan_rows(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Box<dyn Iterator<Item = Result<mmdb_query::Record>> + '_>> {
        scan_rows(&self.storage, self.config.tenant, table, filter, false)
    }

    fn ordered_scan(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
        order: &mmdb_query::SortKey,
    ) -> Result<Option<mmdb_query::RowStream<'_>>> {
        ordered_scan_rows(&self.storage, self.config.tenant, table, filter, order)
    }

    fn hnsw_search(
        &self,
        query: &mmdb_query::VectorRef,
        model: &mmdb_query::ModelId,
        k: usize,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Vec<mmdb_query::Record>> {
        let resolved = resolve_query_vector(query, model, self.embedder.as_deref());
        if let mmdb_query::VectorRef::Text(text) = query {
            let operation_id = Ulid::new();
            self.audit_store.append(&AuditRecord {
                id: Ulid::new(),
                operation_id,
                tenant: self.config.tenant,
                at_ms: crate::now_ms(),
                action: AuditAction::ClientCall,
                name: "query_embedding".into(),
                success: resolved.is_ok(),
                context: AuditContext::default(),
                details: json!({
                    "request": {"type": "text", "text": text},
                    "model": model.0,
                    "response": resolved.as_ref().ok().map(|vector| json!({"dimension": vector.len()})),
                }),
                error: resolved.as_ref().err().map(ToString::to_string),
            })?;
        }
        let vector = resolved?;
        let hits = self
            .vector_store
            .search(self.config.tenant, &model.0, &vector, k)?;
        let mut rows = Vec::with_capacity(hits.len());
        for hit in hits {
            let Some(node) = self.storage.get_node(self.config.tenant, hit.node_id)? else {
                continue;
            };
            let record = node_to_query_record(node).with_score(hit.score);
            if filter
                .map(|pred| query_predicate_matches(&record, pred))
                .unwrap_or(true)
            {
                rows.push(record);
            }
        }
        Ok(rows)
    }

    fn graph_expand(
        &self,
        seeds: Vec<mmdb_query::Record>,
        relation: Option<&str>,
        depth: u8,
    ) -> Result<Vec<mmdb_query::Record>> {
        graph_expand_query_rows_from(
            &self.storage,
            &self.graph_store,
            self.config.tenant,
            seeds,
            relation,
            depth,
        )
    }
}

impl mmdb_query::QuerySource for Database {
    fn range_scan(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Vec<mmdb_query::Record>> {
        self.scan_rows(table, filter)?.collect()
    }

    fn scan_rows(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Box<dyn Iterator<Item = Result<mmdb_query::Record>> + '_>> {
        scan_rows(&self.storage, self.config.tenant, table, filter, false)
    }

    fn ordered_scan(
        &self,
        table: &mmdb_query::TableId,
        filter: Option<&mmdb_query::Predicate>,
        order: &mmdb_query::SortKey,
    ) -> Result<Option<mmdb_query::RowStream<'_>>> {
        ordered_scan_rows(&self.storage, self.config.tenant, table, filter, order)
    }

    fn hnsw_search(
        &self,
        query: &mmdb_query::VectorRef,
        model: &mmdb_query::ModelId,
        k: usize,
        filter: Option<&mmdb_query::Predicate>,
    ) -> Result<Vec<mmdb_query::Record>> {
        let resolved = resolve_query_vector(query, model, self.embedder.as_deref());
        if let mmdb_query::VectorRef::Text(text) = query {
            self.append_audit(
                Ulid::new(),
                AuditAction::ClientCall,
                "query_embedding",
                resolved.is_ok(),
                AuditContext::default(),
                json!({
                    "request": {"type": "text", "text": text},
                    "model": model.0,
                    "response": resolved.as_ref().ok().map(|vector| json!({"dimension": vector.len()})),
                }),
                resolved.as_ref().err().map(ToString::to_string),
            )?;
        }
        let vector = resolved?;
        let hits = self
            .vector_store
            .search(self.config.tenant, &model.0, &vector, k)?;
        let mut rows = Vec::with_capacity(hits.len());
        for hit in hits {
            let Some(node) = self.storage.get_node(self.config.tenant, hit.node_id)? else {
                continue;
            };
            let record = node_to_query_record(node).with_score(hit.score);
            if filter
                .map(|pred| query_predicate_matches(&record, pred))
                .unwrap_or(true)
            {
                rows.push(record);
            }
        }
        Ok(rows)
    }

    fn graph_expand(
        &self,
        seeds: Vec<mmdb_query::Record>,
        relation: Option<&str>,
        depth: u8,
    ) -> Result<Vec<mmdb_query::Record>> {
        self.graph_expand_query_rows(seeds, relation, depth)
    }
}

pub(crate) fn graph_expand_query_rows_from(
    storage: &Storage,
    graph_store: &GraphStore,
    tenant: u32,
    seeds: Vec<mmdb_query::Record>,
    relation: Option<&str>,
    depth: u8,
) -> Result<Vec<mmdb_query::Record>> {
    if depth == 0 {
        return Ok(seeds);
    }

    let mut out = Vec::new();
    let mut emitted = HashSet::new();
    for seed in seeds {
        if emitted.insert(seed.node_id.clone()) {
            out.push(seed.clone());
        }
        let Ok(seed_id) = seed.node_id.parse::<Ulid>() else {
            continue;
        };
        for id in graph_store.bfs(tenant, seed_id, depth as usize, Direction::Out, relation)? {
            let id_string = id.to_string();
            if !emitted.insert(id_string) {
                continue;
            }
            if let Some(node) = storage.get_node(tenant, id)? {
                out.push(node_to_query_record(node));
            }
        }
    }
    Ok(out)
}

pub(crate) fn collect_query_operator(
    op: &mut dyn mmdb_query::PhysicalOperator,
) -> Result<Vec<mmdb_query::Record>> {
    let mut rows = Vec::new();
    while let Some(batch) = op.next_batch()? {
        rows.extend(batch.rows);
    }
    Ok(rows)
}

pub(crate) fn query_stats_from_catalog(stats: mmdb_catalog::TenantStats) -> mmdb_query::Stats {
    let mut histograms = BTreeMap::new();
    histograms.insert(
        mmdb_query::FieldRef::Kind,
        mmdb_query::FieldHistogram::from_counts(
            stats
                .nodes_by_kind
                .into_iter()
                .map(|(kind, count)| (mmdb_query::Literal::NodeKind(kind), count)),
        ),
    );
    mmdb_query::Stats {
        node_rows: stats.total_nodes.min(usize::MAX as u64) as usize,
        estimated_filter_selectivity: 1.0,
        histograms,
    }
}
